//! Deterministic replay of archived NOAA RCC-ACIS (`MultiStnData`) daily climate
//! snowfall and precipitation records from `climate_observations` (`rcc-acis-v1`) footers.

use super::{Error, coverage, sql_string_list};
use base64::{Engine, engine::general_purpose::STANDARD};
use duckdb::Connection;
use noaa_oracle_core::acis::parse_multi_stn;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
};
use time::{
    Date, Duration, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339,
    macros::format_description,
};

const ACIS_URL: &str = "https://data.rcc-acis.org/MultiStnData";
const MAX_JSON_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Deserialize)]
struct Row {
    station_id: String,
    climate_date: String,
    precip_in: Option<f64>,
    precip_status: String,
    snow_in: Option<f64>,
    snow_status: String,
    source_url: String,
    source_sha256: String,
    received_at: String,
}

#[derive(Deserialize)]
struct SourceDocument {
    climate_date: String,
    source_url: String,
    requested_stations: Vec<String>,
    received_at: String,
    encoding: String,
    body: String,
}

#[derive(Deserialize)]
struct Collection {
    version: String,
    requested_at: String,
    completed_at: String,
    #[serde(default)]
    precip_stations: Vec<String>,
    #[serde(default)]
    snow_stations: Vec<String>,
    #[serde(default)]
    rows: Vec<Row>,
    #[serde(default)]
    sources: BTreeMap<String, SourceDocument>,
}

#[derive(Clone, Debug)]
struct DailyMeasurement {
    climate_date: Date,
    received: OffsetDateTime,
    requested: OffsetDateTime,
    snow_in: Option<f64>,
}

#[derive(Default)]
pub(super) struct Evidence {
    rows: BTreeMap<String, Vec<DailyMeasurement>>,
    snow_stations: BTreeSet<String>,
    precip_stations: BTreeSet<String>,
}

fn parse_ts(value: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339).ok()
}

fn parse_date(value: &str) -> Option<Date> {
    Date::parse(value, format_description!("[year]-[month]-[day]")).ok()
}

fn decode_gzip_body(doc: &SourceDocument, expected_hash: &str) -> Option<String> {
    if doc.encoding != "gzip+base64"
        || doc.source_url != ACIS_URL
        || doc.body.len() > (2 * MAX_JSON_BYTES) as usize
    {
        return None;
    }
    let compressed = STANDARD.decode(&doc.body).ok()?;
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(compressed.as_slice())
        .take(MAX_JSON_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_JSON_BYTES {
        return None;
    }
    let actual_hash: String = Sha256::digest(&raw)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual_hash != expected_hash {
        return None;
    }
    String::from_utf8(raw).ok()
}

impl Evidence {
    pub fn read(connection: &Connection, files: &[String]) -> Result<Self, Error> {
        if files.is_empty() {
            return Ok(Self::default());
        }
        let sql = format!(
            "SELECT decode(value) FROM parquet_kv_metadata([{}]) WHERE decode(key) = 'climate_observations'",
            sql_string_list(files)
        );
        let mut statement = connection.prepare(&sql)?;
        let receipts = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Self::decode(&receipts)
    }

    fn decode(receipts: &[String]) -> Result<Self, Error> {
        let mut output = Self::default();
        let now = OffsetDateTime::now_utc();

        for json in receipts {
            let receipt: Collection =
                serde_json::from_str(json).map_err(|_| Error::QualityUnavailable)?;
            if receipt.version != "rcc-acis-v1" {
                continue;
            }
            let requested = parse_ts(&receipt.requested_at).ok_or(Error::QualityUnavailable)?;
            let completed = parse_ts(&receipt.completed_at).ok_or(Error::QualityUnavailable)?;
            if requested > completed || completed > now {
                return Err(Error::QualityUnavailable);
            }
            output
                .precip_stations
                .extend(receipt.precip_stations.iter().cloned());
            output
                .snow_stations
                .extend(receipt.snow_stations.iter().cloned());

            // Replay each unique archived ACIS response once.
            type StationDaily = BTreeMap<String, (Option<f64>, Option<f64>)>;
            let mut replayed: BTreeMap<String, StationDaily> = BTreeMap::new();
            for (hash, doc) in &receipt.sources {
                let (Some(climate_date), Some(doc_received)) =
                    (parse_date(&doc.climate_date), parse_ts(&doc.received_at))
                else {
                    continue;
                };
                if doc_received > completed {
                    continue;
                }
                let Some(raw) = decode_gzip_body(doc, hash) else {
                    continue;
                };
                let wanted: BTreeSet<String> = doc.requested_stations.iter().cloned().collect();
                let Ok(parsed) = parse_multi_stn(&raw, climate_date, &wanted) else {
                    continue;
                };
                let map = parsed
                    .into_iter()
                    .map(|r| {
                        (
                            r.station_id,
                            (r.precip.settlement_inches(), r.snow.settlement_inches()),
                        )
                    })
                    .collect();
                replayed.insert(hash.clone(), map);
            }

            for row in &receipt.rows {
                let climate_date =
                    parse_date(&row.climate_date).ok_or(Error::QualityUnavailable)?;
                let received = parse_ts(&row.received_at).ok_or(Error::QualityUnavailable)?;
                let timing_ok =
                    row.source_url == ACIS_URL && requested <= received && received <= completed;

                let verified = timing_ok
                    .then(|| {
                        replayed
                            .get(&row.source_sha256)
                            .and_then(|map| map.get(&row.station_id))
                            .copied()
                    })
                    .flatten();

                let snow_in = match verified {
                    Some((rp, rs)) => {
                        let _precip_ok = row.precip_status == "validated" && rp == row.precip_in;
                        if row.snow_status == "validated" && rs == row.snow_in {
                            rs
                        } else {
                            None
                        }
                    }
                    None => None,
                };

                output
                    .rows
                    .entry(row.station_id.clone())
                    .or_default()
                    .push(DailyMeasurement {
                        climate_date,
                        received,
                        requested,
                        snow_in,
                    });
            }
        }

        Ok(output)
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.snow_stations.is_empty() && self.precip_stations.is_empty()
    }

    pub fn has_snow_station(&self, station: &str) -> bool {
        self.snow_stations.contains(station) || self.rows.contains_key(station)
    }

    /// Settlement snowfall sum across the window's climate dates `[start.date() .. end.date())`.
    /// Requires a `ClimateDay` window (exact 24h multiples starting at `06:00:00Z`), every climate
    /// date present and non-missing, and final-date collection after `requirement.collected_after`.
    pub fn snow_total(&self, station: &str, requirement: &coverage::Requirement) -> Option<f64> {
        let dates = climate_dates(requirement.start, requirement.end)?;
        let mut selected = BTreeMap::<Date, DailyMeasurement>::new();
        for row in self.rows.get(station)? {
            if !dates.contains(&row.climate_date) {
                continue;
            }
            match selected.get_mut(&row.climate_date) {
                Some(old) if row.received < old.received => {}
                Some(old) if row.received == old.received => {
                    if old.snow_in != row.snow_in {
                        old.snow_in = None;
                    }
                }
                _ => {
                    selected.insert(row.climate_date, row.clone());
                }
            }
        }

        let last_date = *dates.last()?;
        let mut total = 0.0;
        for date in dates {
            let row = selected.get(&date)?;
            if date == last_date && row.requested < requirement.collected_after {
                return None;
            }
            total += row.snow_in?;
        }
        total.is_finite().then_some(total)
    }

    /// Provisional snowfall sum across any verified climate dates available so far.
    pub fn provisional_snow(
        &self,
        station: &str,
        start: OffsetDateTime,
        end: OffsetDateTime,
    ) -> Option<f64> {
        let dates = climate_dates(start, end)?;
        let mut selected = BTreeMap::<Date, (OffsetDateTime, f64)>::new();
        for row in self.rows.get(station)? {
            if !dates.contains(&row.climate_date) {
                continue;
            }
            let Some(snow) = row.snow_in else {
                continue;
            };
            match selected.get(&row.climate_date) {
                Some((prev_recv, _)) if row.received <= *prev_recv => {}
                _ => {
                    selected.insert(row.climate_date, (row.received, snow));
                }
            }
        }
        if selected.is_empty() {
            return None;
        }
        let total: f64 = selected.values().map(|(_, v)| *v).sum();
        total.is_finite().then_some(total)
    }

    pub fn recent_snow_stations(&self, requested: &[String], now: OffsetDateTime) -> Vec<String> {
        requested
            .iter()
            .filter(|station| {
                self.snow_stations.contains(*station)
                    || self.rows.get(*station).is_some_and(|rows| {
                        rows.iter().any(|row| {
                            row.snow_in.is_some() && row.received >= now - Duration::days(3)
                        })
                    })
            })
            .cloned()
            .collect()
    }
}

/// Climate dates covered by a `ClimateDay` window: exact 24h multiples starting at `06:00:00Z`.
pub(super) fn climate_dates(start: OffsetDateTime, end: OffsetDateTime) -> Option<Vec<Date>> {
    let start_utc = start.to_offset(UtcOffset::UTC);
    let end_utc = end.to_offset(UtcOffset::UTC);
    let length = end_utc - start_utc;
    if length < Duration::DAY
        || length.whole_seconds() % 86_400 != 0
        || start_utc.hour() != 6
        || start_utc.minute() != 0
        || start_utc.second() != 0
        || start_utc.nanosecond() != 0
    {
        return None;
    }
    let days = length.whole_days();
    let base = start_utc.date();
    Some((0..days).map(|d| base + Duration::days(d)).collect())
}

/// Fuzzing harness for `climate_observations` Parquet KV receipt decoding.
pub(super) fn fuzz_receipt(json: &str) {
    if let Ok(evidence) = Evidence::decode(&[json.to_owned()]) {
        let _ = evidence.recent_snow_stations(
            &["KMSP".into()],
            time::macros::datetime!(2026-12-17 16:00 UTC),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;
    use time::macros::datetime;

    fn make_receipt(
        raw_json: &str,
        hash_override: Option<&str>,
        rows: serde_json::Value,
    ) -> String {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw_json.as_bytes()).unwrap();
        let gz = enc.finish().unwrap();
        let hash: String = hash_override.map(str::to_owned).unwrap_or_else(|| {
            Sha256::digest(raw_json.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        });
        serde_json::json!({
            "version": "rcc-acis-v1",
            "requested_at": "2026-01-16T12:30:00Z",
            "completed_at": "2026-01-16T12:31:00Z",
            "precip_stations": ["KMSP", "KORD"],
            "snow_stations": ["KMSP", "KORD"],
            "rows": rows,
            "sources": {
                hash: {
                    "climate_date": "2026-01-15",
                    "source_url": ACIS_URL,
                    "requested_stations": ["KMSP", "KORD"],
                    "received_at": "2026-01-16T12:30:30Z",
                    "encoding": "gzip+base64",
                    "body": STANDARD.encode(gz),
                }
            }
        })
        .to_string()
    }

    #[test]
    fn replays_valid_trace_and_rejects_missing_or_tampered_acis_receipts() {
        let raw = r#"{"data":[
            {"meta":{"sids":["KMSP 5"]},"data":["0.42","4.5"]},
            {"meta":{"sids":["KORD 5"]},"data":["T","T"]}
        ]}"#;
        let hash: String = Sha256::digest(raw.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let rows = serde_json::json!([
            {
                "station_id": "KMSP",
                "climate_date": "2026-01-15",
                "precip_in": 0.42,
                "precip_status": "validated",
                "snow_in": 4.5,
                "snow_status": "validated",
                "source_url": ACIS_URL,
                "source_sha256": hash,
                "received_at": "2026-01-16T12:30:30Z"
            },
            {
                "station_id": "KORD",
                "climate_date": "2026-01-15",
                "precip_in": 0.0,
                "precip_status": "validated",
                "snow_in": 0.0,
                "snow_status": "validated",
                "source_url": ACIS_URL,
                "source_sha256": hash,
                "received_at": "2026-01-16T12:30:30Z"
            }
        ]);
        let receipt = make_receipt(raw, None, rows.clone());
        let evidence = Evidence::decode(&[receipt]).unwrap();
        let req = coverage::Requirement {
            start: datetime!(2026-01-15 06:00 UTC),
            end: datetime!(2026-01-16 06:00 UTC),
            stations: vec!["KMSP".into(), "KORD".into()],
            collected_after: datetime!(2026-01-16 12:00 UTC),
            groups: vec![],
            metrics: vec!["snow_amt".into()],
            decisive: vec![],
        };
        assert_eq!(evidence.snow_total("KMSP", &req), Some(4.5));
        assert_eq!(evidence.snow_total("KORD", &req), Some(0.0));
        assert_eq!(
            evidence.provisional_snow("KMSP", req.start, req.end),
            Some(4.5)
        );

        // Non-ClimateDay window (00:00Z start) is rejected.
        let non_climate = coverage::Requirement {
            start: datetime!(2026-01-15 00:00 UTC),
            end: datetime!(2026-01-16 00:00 UTC),
            ..req.clone()
        };
        assert_eq!(evidence.snow_total("KMSP", &non_climate), None);

        // Collection before collected_after holds settlement.
        let later_req = coverage::Requirement {
            collected_after: datetime!(2026-01-16 13:00 UTC),
            ..req.clone()
        };
        assert_eq!(evidence.snow_total("KMSP", &later_req), None);

        // Tampered hash fails replay and holds settlement.
        let bad_hash = "0".repeat(64);
        let tampered = make_receipt(raw, Some(bad_hash.as_str()), rows);
        let tampered_evidence = Evidence::decode(&[tampered]).unwrap();
        assert_eq!(tampered_evidence.snow_total("KMSP", &req), None);
    }
}
