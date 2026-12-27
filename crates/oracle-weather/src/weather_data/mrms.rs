//! Deterministic replay of archived NOAA MRMS `MultiSensor_QPE_01H_Pass2_00.00`
//! hourly precipitation grids from `mrms_precipitation` (`noaa-mrms-v1`) Parquet KV footers.

use super::{Error, coverage, sql_string_list};
use base64::{Engine, engine::general_purpose::STANDARD};
use duckdb::Connection;
use noaa_oracle_core::mrms::{MrmsDomain, StationCoord, extract_stations_gz};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

const MRMS_PREFIX: &str = "https://noaa-mrms-pds.s3.amazonaws.com/";
const MAX_GZ_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Deserialize)]
struct Row {
    station_id: String,
    domain: String,
    start: String,
    end: String,
    liquid_in: Option<f64>,
    grid_row: u32,
    grid_col: u32,
    status: String,
    reason: Option<String>,
    source_url: String,
    source_sha256: String,
    received_at: String,
}

#[derive(Deserialize)]
struct SourceDocument {
    domain: String,
    start: String,
    end: String,
    source_url: String,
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
    supported_stations: Vec<String>,
    #[serde(default)]
    rows: Vec<Row>,
    #[serde(default)]
    sources: BTreeMap<String, SourceDocument>,
}

#[derive(Clone, Debug)]
struct HourlyMeasurement {
    start: OffsetDateTime,
    end: OffsetDateTime,
    received: OffsetDateTime,
    requested: OffsetDateTime,
    amount: Option<f64>,
}

#[derive(Default)]
pub(super) struct Evidence {
    rows: BTreeMap<String, Vec<HourlyMeasurement>>,
    supported: BTreeSet<String>,
}

fn parse_ts(value: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339).ok()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

type GridCell = (u32, u32, Option<f64>);
type StationGrid = BTreeMap<String, Vec<GridCell>>;

fn round_2dp(value: f64) -> Option<f64> {
    format!("{value:.2}").parse::<f64>().ok()
}

/// One replay owns one immutable station selection. Adjacent publications
/// overlap by several hours. Keep only extracted station values, never grid
/// bodies, and bound reuse even for a month of observations.
pub(super) struct Replay<'a> {
    stations: &'a BTreeMap<String, (f64, f64)>,
    window: Option<(OffsetDateTime, OffsetDateTime)>,
    grids: BTreeMap<(MrmsDomain, OffsetDateTime, String), Rc<StationGrid>>,
    pub(super) evidence: Evidence,
}

impl<'a> Replay<'a> {
    pub(super) fn new(
        stations: &'a BTreeMap<String, (f64, f64)>,
        window: Option<(OffsetDateTime, OffsetDateTime)>,
    ) -> Self {
        Self {
            stations,
            window,
            grids: BTreeMap::new(),
            evidence: Evidence::default(),
        }
    }

    fn grid(
        &mut self,
        hash: &str,
        doc: &SourceDocument,
        completed: OffsetDateTime,
    ) -> Option<Rc<StationGrid>> {
        let domain = MrmsDomain::parse(&doc.domain)?;
        let start = parse_ts(&doc.start)?;
        let end = parse_ts(&doc.end)?;
        if self
            .window
            .is_some_and(|(from, to)| start < from || end > to)
            || end - start != Duration::HOUR
            || end.minute() != 0
            || end.second() != 0
            || doc.source_url != domain.pass2_hourly_url(end)
            || parse_ts(&doc.received_at)? > completed
            || doc.encoding != "grib2+gzip+base64"
            || !doc.source_url.starts_with(MRMS_PREFIX)
            || doc.body.len() > 2 * MAX_GZ_BYTES
        {
            return None;
        }
        let mut coords = Vec::new();
        for (id, &(lat, lon)) in self.stations {
            if MrmsDomain::for_coords(lat, lon) == Some(domain) {
                coords.push(StationCoord {
                    station_id: id.clone(),
                    latitude: lat,
                    longitude: lon,
                });
            }
            // Legacy daemon releases (<= v2.10.2) passed 2-decimal NDFD-rounded
            // coordinates into MRMS extraction. Allow verifying those archived
            // receipts against the same SHA-256-verified GRIB2 grid.
            if let (Some(rlat), Some(rlon)) = (round_2dp(lat), round_2dp(lon))
                && (rlat != lat || rlon != lon)
                && MrmsDomain::for_coords(rlat, rlon) == Some(domain)
            {
                coords.push(StationCoord {
                    station_id: id.clone(),
                    latitude: rlat,
                    longitude: rlon,
                });
            }
        }
        if coords.is_empty() {
            return None;
        }
        // A repeated hash in the receipt is only a claim. Verify this
        // document's bytes and metadata before reusing a decoded grid.
        let gz_bytes = STANDARD.decode(&doc.body).ok()?;
        if gz_bytes.len() > MAX_GZ_BYTES || sha256_hex(&gz_bytes) != hash {
            return None;
        }
        let key = (domain, end, hash.to_owned());
        if let Some(values) = self.grids.get(&key) {
            return Some(values.clone());
        }
        let grid = extract_stations_gz(&gz_bytes, &coords).ok()?;
        if grid.valid_end != end {
            return None;
        }
        let mut by_station: StationGrid = BTreeMap::new();
        for s in grid.stations {
            let entry = by_station.entry(s.station_id).or_default();
            let cell = (s.grid_row, s.grid_col, s.liquid_in);
            if !entry.contains(&cell) {
                entry.push(cell);
            }
        }
        let values = Rc::new(by_station);
        if self.grids.len() >= 32 {
            self.grids.clear();
        }
        self.grids.insert(key, values.clone());
        Some(values)
    }

    pub(super) fn add_receipt(&mut self, json: &str) -> Result<(), Error> {
        let receipt: Collection =
            serde_json::from_str(json).map_err(|_| Error::QualityUnavailable)?;
        if receipt.version != "noaa-mrms-v1" {
            return Ok(());
        }
        let requested = parse_ts(&receipt.requested_at).ok_or(Error::QualityUnavailable)?;
        let completed = parse_ts(&receipt.completed_at).ok_or(Error::QualityUnavailable)?;
        if requested > completed || completed > OffsetDateTime::now_utc() {
            return Err(Error::QualityUnavailable);
        }
        self.evidence.supported.extend(receipt.supported_stations);
        // Only sources actually present and verified in this receipt can
        // substantiate its rows, including corrected and conflicting ones.
        let mut replayed = BTreeMap::new();
        if !self.stations.is_empty() {
            for (hash, doc) in &receipt.sources {
                if let Some(values) = self.grid(hash, doc, completed) {
                    replayed.insert(hash, values);
                }
            }
        }
        for row in &receipt.rows {
            let start = parse_ts(&row.start).ok_or(Error::QualityUnavailable)?;
            let end = parse_ts(&row.end).ok_or(Error::QualityUnavailable)?;
            let received = parse_ts(&row.received_at).ok_or(Error::QualityUnavailable)?;
            if self.window.is_some_and(|(from, to)| {
                start < from || end > to || !self.stations.contains_key(&row.station_id)
            }) {
                continue;
            }
            let row_domain = MrmsDomain::parse(&row.domain);
            let valid_timing = end - start == Duration::HOUR
                && end.minute() == 0
                && end.second() == 0
                && end.nanosecond() == 0
                && end <= received
                && requested <= received
                && received <= completed
                && row_domain.is_some_and(|d| row.source_url == d.pass2_hourly_url(end));

            let amount = if !valid_timing || row.status != "validated" || row.reason.is_some() {
                None
            } else if self.stations.contains_key(&row.station_id) {
                replayed
                    .get(&row.source_sha256)
                    .and_then(|map| map.get(&row.station_id))
                    .and_then(|cells| {
                        let claimed = row.liquid_in?;
                        cells.iter().find_map(|&(gr, gc, replayed_val)| {
                            let val = replayed_val?;
                            (gr == row.grid_row
                                && gc == row.grid_col
                                && (val - claimed).abs() < 1e-8
                                && val.is_finite()
                                && val >= 0.0)
                                .then_some(val)
                        })
                    })
            } else if self.stations.is_empty() {
                // Capability-only scan: verify source document exists and hash is well-formed.
                receipt
                    .sources
                    .contains_key(&row.source_sha256)
                    .then_some(row.liquid_in)
                    .flatten()
                    .filter(|v| v.is_finite() && *v >= 0.0)
            } else {
                None
            };

            self.evidence
                .rows
                .entry(row.station_id.clone())
                .or_default()
                .push(HourlyMeasurement {
                    start,
                    end,
                    received,
                    requested,
                    amount,
                });
        }
        Ok(())
    }
}

impl Evidence {
    /// Empty coordinates request capability metadata only.
    pub fn read(
        connection: &Connection,
        files: &[String],
        station_coords: &BTreeMap<String, (f64, f64)>,
    ) -> Result<Self, Error> {
        let mut replay = Replay::new(station_coords, None);
        for chunk in files.chunks(4) {
            let sql = format!(
                "SELECT decode(value) FROM parquet_kv_metadata([{}]) WHERE decode(key) = 'mrms_precipitation'",
                sql_string_list(chunk)
            );
            let mut statement = connection.prepare(&sql)?;
            for json in statement.query_map([], |row| row.get::<_, String>(0))? {
                replay.add_receipt(&json?)?;
            }
        }
        Ok(replay.evidence)
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.supported.is_empty()
    }

    /// Return the exact gap-free UTC hourly series `(start, end, liquid_in)` covering
    /// `[requirement.start, requirement.end)`, or `None` if any hour is missing/unverified.
    pub fn hourly_series(
        &self,
        station: &str,
        requirement: &coverage::Requirement,
    ) -> Option<Vec<(OffsetDateTime, OffsetDateTime, f64)>> {
        let mut selected = BTreeMap::<OffsetDateTime, HourlyMeasurement>::new();
        for row in self.rows.get(station)? {
            if row.start < requirement.start || row.end > requirement.end {
                continue;
            }
            match selected.get_mut(&row.start) {
                Some(old) if row.received < old.received => {}
                Some(old) if row.received == old.received => {
                    if old.amount != row.amount || old.end != row.end {
                        old.amount = None;
                    }
                }
                _ => {
                    selected.insert(row.start, row.clone());
                }
            }
        }

        let mut cursor = requirement.start;
        let mut series = Vec::new();
        while cursor < requirement.end {
            let row = selected.get(&cursor)?;
            if row.end <= cursor || row.end > requirement.end {
                return None;
            }
            if row.end == requirement.end && row.requested < requirement.hourly_collected_after() {
                return None;
            }
            let amount = row.amount?;
            series.push((row.start, row.end, amount));
            cursor = row.end;
        }
        (cursor == requirement.end).then_some(series)
    }

    /// Verified MRMS hours available so far in `[start, end)`, sorted by hour start,
    /// for live provisional leaderboard display.
    pub fn provisional_series(
        &self,
        station: &str,
        start: OffsetDateTime,
        end: OffsetDateTime,
    ) -> Vec<(OffsetDateTime, OffsetDateTime, f64)> {
        let Some(rows) = self.rows.get(station) else {
            return Vec::new();
        };
        let mut by_hour = BTreeMap::<OffsetDateTime, (OffsetDateTime, OffsetDateTime, f64)>::new();
        for row in rows {
            if row.start < start || row.end > end {
                continue;
            }
            let Some(amount) = row.amount else {
                continue;
            };
            match by_hour.get(&row.start) {
                Some((_, prev_recv, _)) if row.received <= *prev_recv => {}
                _ => {
                    by_hour.insert(row.start, (row.end, row.received, amount));
                }
            }
        }
        by_hour
            .into_iter()
            .map(|(h_start, (h_end, _, amt))| (h_start, h_end, amt))
            .collect()
    }

    pub fn recent_stations(&self, requested: &[String], now: OffsetDateTime) -> Vec<String> {
        requested
            .iter()
            .filter(|station| {
                self.rows.get(*station).is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row.amount.is_some()
                            && row.end >= now - Duration::hours(6)
                            && row.end <= now
                            && row.received >= now - Duration::hours(6)
                    })
                })
            })
            .cloned()
            .collect()
    }
}

/// Fuzzing harness for `mrms_precipitation` Parquet KV receipt decoding.
pub(super) fn fuzz_receipt(json: &str) {
    let coords = BTreeMap::new();
    let mut replay = Replay::new(&coords, None);
    if replay.add_receipt(json).is_ok() {
        let _ = replay.evidence.recent_stations(
            &["KORD".into()],
            time::macros::datetime!(2026-12-17 16:00 UTC),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use time::macros::datetime;

    // Synthetic gzip GRIB2 constant fields (2 x 2 cells at 42 N, 88 W).
    // Both have the same valid hour. The second corrects zero to 25.4 mm.
    const DRY: &str = "H4sIAAAAAAAC/3MP8nRiYLjIxAABE4FYlBHKYX/JKCgAZXswM+ABTFAM4TTcaxAwSwExTv0QMCvvYGAQhmKg4axAgoVBE6oWYhUb238gycpuDgQABxGIgJEAAAA=";
    const WET: &str = "H4sIAAAAAAAC/3MP8nRiYLjIxAABE4FYlBHKYX/JKCgAZXswM+ABTFAM4TTcaxAwSwExTv0QMCvvYGAQhmKg4axAgoVB07kOrBZiFRvbfyDJym4OBACxKRnLkQAAAA==";

    fn receipt(body: &str, amount: f64, received: &str) -> Value {
        let hash = sha256_hex(&STANDARD.decode(body).unwrap());
        let url = MrmsDomain::Conus.pass2_hourly_url(datetime!(2025-01-17 16:00 UTC));
        json!({
            "version":"noaa-mrms-v1", "requested_at":"2025-01-17T17:00:00Z",
            "completed_at":"2025-01-17T18:00:00Z",
            "sources":{ (hash.clone()): {
                "domain":"conus", "start":"2025-01-17T15:00:00Z", "end":"2025-01-17T16:00:00Z",
                "source_url":url, "received_at":received, "encoding":"grib2+gzip+base64", "body":body
            }},
            "rows":[{
                "station_id":"KORD", "domain":"conus", "start":"2025-01-17T15:00:00Z",
                "end":"2025-01-17T16:00:00Z", "liquid_in":amount, "grid_row":0, "grid_col":0,
                "status":"validated", "source_url":url, "source_sha256":hash,"received_at":received
            }]
        })
    }

    #[test]
    fn overlapping_receipts_reuse_verified_grids_and_preserve_corrections() {
        let coords = BTreeMap::from([("KORD".to_owned(), (42.0, -88.0))]);
        let start = datetime!(2025-01-17 15:00 UTC);
        let end = start + Duration::HOUR;
        let dry = receipt(DRY, 0.0, "2025-01-17T17:10:00Z");
        let wet = receipt(WET, 1.0, "2025-01-17T17:20:00Z");
        let mut replay = Replay::new(&coords, Some((start, end)));
        replay.add_receipt(&dry.to_string()).unwrap();
        let first = replay.grids.values().next().unwrap().clone();
        replay.add_receipt(&dry.to_string()).unwrap();
        assert!(Rc::ptr_eq(&first, replay.grids.values().next().unwrap()));
        assert_eq!(
            replay.evidence.provisional_series("KORD", start, end),
            vec![(start, end, 0.0)]
        );
        replay.add_receipt(&wet.to_string()).unwrap();
        assert_eq!(
            replay.evidence.provisional_series("KORD", start, end),
            vec![(start, end, 1.0)]
        );
        let mut later = Replay::new(&coords, Some((end, end + Duration::HOUR)));
        later.add_receipt(&dry.to_string()).unwrap();
        assert!(later.grids.is_empty());
        assert!(later.evidence.rows.is_empty());
    }

    #[test]
    fn cached_grid_cannot_validate_a_missing_changed_or_misreported_source() {
        let coords = BTreeMap::from([("KORD".to_owned(), (42.0, -88.0))]);
        let mut replay = Replay::new(&coords, None);
        let valid = receipt(DRY, 0.0, "2025-01-17T17:10:00Z");
        replay.add_receipt(&valid.to_string()).unwrap();
        let hash = valid["rows"][0]["source_sha256"].as_str().unwrap();
        let mut missing = valid.clone();
        missing["sources"] = json!({});
        let mut changed = valid.clone();
        changed["sources"][hash]["body"] = json!(WET);
        let mut wrong = valid.clone();
        wrong["rows"][0]["grid_col"] = json!(1);
        let mut late = valid.clone();
        late["sources"][hash]["received_at"] = json!("2025-01-17T19:00:00Z");
        for bad in [missing, changed, wrong, late] {
            replay.add_receipt(&bad.to_string()).unwrap();
        }
        let amounts: Vec<_> = replay.evidence.rows["KORD"]
            .iter()
            .map(|r| r.amount)
            .collect();
        assert_eq!(amounts, [Some(0.0), None, None, None, None]);
    }

    #[test]
    fn long_signing_delay_caps_mrms_freshness_at_two_hours() {
        let coords = BTreeMap::from([("KORD".to_owned(), (42.0, -88.0))]);
        let start = datetime!(2025-01-17 15:00 UTC);
        let end = start + Duration::HOUR;
        let long_req = coverage::Requirement {
            start,
            end,
            stations: vec!["KORD".into()],
            collected_after: end + Duration::hours(6),
            groups: vec!["precipitation"],
            metrics: vec!["precip_amt".into()],
            decisive: vec![],
        };
        let with_requested = |requested_at: &str, received_at: &str| {
            let mut value = receipt(WET, 1.0, received_at);
            value["requested_at"] = json!(requested_at);
            value["completed_at"] = json!("2025-01-17T18:30:00Z");
            let mut replay = Replay::new(&coords, Some((start, end)));
            replay.add_receipt(&value.to_string()).unwrap();
            replay.evidence
        };

        let at_cap = with_requested("2025-01-17T18:00:00Z", "2025-01-17T18:05:00Z");
        assert_eq!(
            at_cap.hourly_series("KORD", &long_req),
            Some(vec![(start, end, 1.0)])
        );

        let before_cap = with_requested("2025-01-17T17:59:59Z", "2025-01-17T18:05:00Z");
        assert_eq!(before_cap.hourly_series("KORD", &long_req), None);
    }

    #[test]
    fn replay_verifies_full_precision_and_legacy_two_decimal_cells_only() {
        // Full precision (41.9960, -87.9960) maps to (1, 1); legacy 2dp (42.00, -88.00) maps to (0, 0).
        let coords = BTreeMap::from([("KORD".to_owned(), (41.9960, -87.9960))]);
        let mut replay = Replay::new(&coords, None);

        let mut exact = receipt(WET, 1.0, "2025-01-17T17:10:00Z");
        exact["rows"][0]["grid_row"] = json!(1);
        exact["rows"][0]["grid_col"] = json!(1);

        let legacy_2dp = receipt(WET, 1.0, "2025-01-17T17:15:00Z"); // (0, 0)

        let mut wrong_cell = receipt(WET, 1.0, "2025-01-17T17:20:00Z");
        wrong_cell["rows"][0]["grid_row"] = json!(0);
        wrong_cell["rows"][0]["grid_col"] = json!(1);

        let wrong_val = receipt(WET, 0.5, "2025-01-17T17:25:00Z"); // (0, 0) with tampered amount

        for rec in [exact, legacy_2dp, wrong_cell, wrong_val] {
            replay.add_receipt(&rec.to_string()).unwrap();
        }
        let amounts: Vec<_> = replay.evidence.rows["KORD"]
            .iter()
            .map(|r| r.amount)
            .collect();
        assert_eq!(amounts, [Some(1.0), Some(1.0), None, None]);
    }
}
