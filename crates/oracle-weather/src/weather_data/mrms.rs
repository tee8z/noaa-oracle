//! Deterministic replay of archived NOAA MRMS `MultiSensor_QPE_01H_Pass2_00.00`
//! hourly precipitation grids from `mrms_precipitation` (`noaa-mrms-v1`) Parquet KV footers.

use super::{Error, coverage, sql_string_list};
use base64::{Engine, engine::general_purpose::STANDARD};
use duckdb::Connection;
use noaa_oracle_core::mrms::{MrmsDomain, StationCoord, extract_stations_gz};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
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

impl Evidence {
    /// Read and cryptographically replay archived MRMS hourly grids for `station_coords`.
    /// Passing an empty `station_coords` map verifies only source metadata/capability (used for
    /// `/stations/window-compatibility` recent-station discovery without decoding every grid).
    pub fn read(
        connection: &Connection,
        files: &[String],
        station_coords: &BTreeMap<String, (f64, f64)>,
    ) -> Result<Self, Error> {
        if files.is_empty() {
            return Ok(Self::default());
        }
        let sql = format!(
            "SELECT decode(value) FROM parquet_kv_metadata([{}]) WHERE decode(key) = 'mrms_precipitation'",
            sql_string_list(files)
        );
        let mut statement = connection.prepare(&sql)?;
        let receipts = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Self::decode(&receipts, station_coords)
    }

    fn decode(
        receipts: &[String],
        station_coords: &BTreeMap<String, (f64, f64)>,
    ) -> Result<Self, Error> {
        let mut output = Self::default();
        let now = OffsetDateTime::now_utc();

        for json in receipts {
            let receipt: Collection =
                serde_json::from_str(json).map_err(|_| Error::QualityUnavailable)?;
            if receipt.version != "noaa-mrms-v1" {
                continue;
            }
            let requested = parse_ts(&receipt.requested_at).ok_or(Error::QualityUnavailable)?;
            let completed = parse_ts(&receipt.completed_at).ok_or(Error::QualityUnavailable)?;
            if requested > completed || completed > now {
                return Err(Error::QualityUnavailable);
            }
            output
                .supported
                .extend(receipt.supported_stations.iter().cloned());

            // Replay each unique archived `.grib2.gz` once for the requested stations.
            type StationGridValues = BTreeMap<String, (u32, u32, Option<f64>)>;
            let mut replayed: BTreeMap<String, StationGridValues> = BTreeMap::new();
            if !station_coords.is_empty() {
                for (hash, doc) in &receipt.sources {
                    if doc.encoding != "grib2+gzip+base64"
                        || !doc.source_url.starts_with(MRMS_PREFIX)
                        || doc.body.len() > 2 * MAX_GZ_BYTES
                    {
                        continue;
                    }
                    let Some(domain) = MrmsDomain::parse(&doc.domain) else {
                        continue;
                    };
                    let (Some(start), Some(end), Some(doc_received)) = (
                        parse_ts(&doc.start),
                        parse_ts(&doc.end),
                        parse_ts(&doc.received_at),
                    ) else {
                        continue;
                    };
                    if end - start != Duration::HOUR
                        || end.minute() != 0
                        || end.second() != 0
                        || doc.source_url != domain.pass2_hourly_url(end)
                        || doc_received > completed
                    {
                        continue;
                    }
                    let Ok(gz_bytes) = STANDARD.decode(&doc.body) else {
                        continue;
                    };
                    if gz_bytes.len() > MAX_GZ_BYTES || sha256_hex(&gz_bytes) != *hash {
                        continue;
                    }
                    let coords: Vec<StationCoord> = station_coords
                        .iter()
                        .filter(|(_, (lat, lon))| {
                            MrmsDomain::for_coords(*lat, *lon) == Some(domain)
                        })
                        .map(|(id, (lat, lon))| StationCoord {
                            station_id: id.clone(),
                            latitude: *lat,
                            longitude: *lon,
                        })
                        .collect();
                    if coords.is_empty() {
                        continue;
                    }
                    let Ok(grid) = extract_stations_gz(&gz_bytes, &coords) else {
                        continue;
                    };
                    if grid.valid_end != end {
                        continue;
                    }
                    let map = grid
                        .stations
                        .into_iter()
                        .map(|s| (s.station_id, (s.grid_row, s.grid_col, s.liquid_in)))
                        .collect();
                    replayed.insert(hash.clone(), map);
                }
            }

            for row in &receipt.rows {
                let start = parse_ts(&row.start).ok_or(Error::QualityUnavailable)?;
                let end = parse_ts(&row.end).ok_or(Error::QualityUnavailable)?;
                let received = parse_ts(&row.received_at).ok_or(Error::QualityUnavailable)?;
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
                } else if station_coords.contains_key(&row.station_id) {
                    replayed
                        .get(&row.source_sha256)
                        .and_then(|map| map.get(&row.station_id))
                        .and_then(|&(gr, gc, replayed_val)| {
                            let val = replayed_val?;
                            let claimed = row.liquid_in?;
                            (gr == row.grid_row
                                && gc == row.grid_col
                                && (val - claimed).abs() < 1e-8
                                && val.is_finite()
                                && val >= 0.0)
                                .then_some(val)
                        })
                } else if station_coords.is_empty() {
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

                output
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
        }

        Ok(output)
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
            if row.end == requirement.end && row.requested < requirement.collected_after {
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
    if let Ok(evidence) = Evidence::decode(&[json.to_owned()], &coords) {
        let _ = evidence.recent_stations(
            &["KORD".into()],
            time::macros::datetime!(2026-12-17 16:00 UTC),
        );
    }
}
