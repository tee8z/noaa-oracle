//! Pure-Rust parser for NOAA Regional Climate Center ACIS (`MultiStnData`) bulk JSON.
//!
//! ACIS (funded by NOAA NCEI, powering `weather.gov`'s NOWData) aggregates official
//! NWS `CLI`/`CF6`/`DSM` daily climate reports into a structured bulk JSON endpoint
//! covering ~940 US METAR stations for daily liquid precipitation (`pcpn`) and ~320
//! US airports for human-verified daily snowfall (`snow`), in 3 POST requests total.

use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use time::{Date, macros::format_description};

/// Maximum physically plausible 24-hour liquid precipitation accepted from ACIS (inches).
const MAX_DAILY_PRECIP_IN: f64 = 50.0;
/// Maximum physically plausible 24-hour snowfall accepted from ACIS (inches).
const MAX_DAILY_SNOW_IN: f64 = 120.0;

/// Decoded single-metric daily observation from ACIS.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AcisValue {
    /// Quantitative measurement in inches.
    Measured(f64),
    /// NWS Trace (`"T"`): `< 0.005"` liquid or `< 0.05"` snow. Normalized to `0.0` for settlement.
    Trace,
    /// Missing (`"M"`) or subsequent (`"S"`): stays `None` and holds settlement.
    Missing,
    /// Malformed or physically out-of-range reading.
    Rejected(String),
}

impl AcisValue {
    /// Value used for quantitative settlement (`Trace` normalizes to `0.0`; `Missing`/`Rejected` are `None`).
    pub fn settlement_inches(&self) -> Option<f64> {
        match self {
            Self::Measured(v) => Some(*v),
            Self::Trace => Some(0.0),
            Self::Missing | Self::Rejected(_) => None,
        }
    }

    pub fn is_trace(&self) -> bool {
        matches!(self, Self::Trace)
    }

    pub fn status(&self) -> &'static str {
        match self {
            Self::Measured(_) | Self::Trace => "validated",
            Self::Missing => "missing",
            Self::Rejected(_) => "rejected",
        }
    }

    pub fn reason(&self) -> Option<String> {
        match self {
            Self::Measured(_) | Self::Trace => None,
            Self::Missing => Some("ACIS reported missing value".into()),
            Self::Rejected(reason) => Some(reason.clone()),
        }
    }
}

/// One station's parsed daily climate observation from an ACIS `MultiStnData` payload.
#[derive(Clone, Debug, PartialEq)]
pub struct AcisStationDay {
    /// Canonical 4-character ICAO station ID (from ACIS `sids` type `5`, e.g. `KORD`, `KNYC`, `PANC`).
    pub station_id: String,
    pub climate_date: Date,
    pub precip: AcisValue,
    pub snow: AcisValue,
    /// Whether ACIS's `valid_daterange` indicates recent precip reporting at this station.
    pub precip_active: bool,
    /// Whether ACIS's `valid_daterange` indicates recent snowfall reporting at this station.
    pub snow_active: bool,
}

#[derive(Deserialize)]
struct MultiStnResponse {
    #[serde(default)]
    data: Vec<StationEntry>,
}

#[derive(Deserialize)]
struct StationEntry {
    meta: StationMeta,
    #[serde(default)]
    data: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct StationMeta {
    #[serde(default)]
    sids: Vec<String>,
    #[serde(default)]
    valid_daterange: Vec<Vec<String>>,
}

/// Parse an ACIS `MultiStnData` JSON response for `climate_date` (`elems = ["pcpn", "snow"]` with `add = "f,s"`).
///
/// Only stations whose ACIS ICAO identifier (sid type `5`) unambiguously matches one entry
/// in `requested_stations` are retained; duplicate or conflicting entries in the same response
/// are rejected.
pub fn parse_multi_stn(
    body: &str,
    climate_date: Date,
    requested_stations: &BTreeSet<String>,
) -> Result<Vec<AcisStationDay>> {
    let response: MultiStnResponse =
        serde_json::from_str(body).map_err(|e| anyhow!("invalid ACIS JSON: {e}"))?;
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();

    for entry in response.data {
        let Some(station_id) = match_icao(&entry.meta.sids, requested_stations) else {
            continue;
        };
        ensure!(
            seen.insert(station_id.clone()),
            "ACIS response contains duplicate rows for {station_id}"
        );
        ensure!(
            entry.data.len() == 2,
            "ACIS row for {station_id} expected 2 elements (pcpn, snow), found {}",
            entry.data.len()
        );
        let precip = parse_cell(&entry.data[0], MAX_DAILY_PRECIP_IN);
        let snow = parse_cell(&entry.data[1], MAX_DAILY_SNOW_IN);
        let precip_active = range_active(entry.meta.valid_daterange.first(), climate_date);
        let snow_active = range_active(entry.meta.valid_daterange.get(1), climate_date);
        rows.push(AcisStationDay {
            station_id,
            climate_date,
            precip,
            snow,
            precip_active,
            snow_active,
        });
    }

    Ok(rows)
}

fn match_icao(sids: &[String], requested: &BTreeSet<String>) -> Option<String> {
    let mut matched: Option<String> = None;
    for sid in sids {
        let mut parts = sid.split_whitespace();
        let (Some(code), Some(kind), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        // ACIS sid type 5 is the 4-letter ICAO code (e.g. "KORD 5", "KNYC 5", "PANC 5").
        if kind != "5" {
            continue;
        }
        if requested.contains(code) {
            if let Some(prev) = &matched {
                if prev != code {
                    return None; // ambiguous ICAO match
                }
            } else {
                matched = Some(code.to_owned());
            }
        }
    }
    matched
}

fn parse_cell(cell: &serde_json::Value, max_inches: f64) -> AcisValue {
    let (raw_val, flag) = match cell {
        serde_json::Value::String(val) => (val.trim(), ""),
        serde_json::Value::Array(items) => {
            let Some(val) = items.first().and_then(|v| v.as_str()) else {
                return AcisValue::Rejected("non-string ACIS cell value".into());
            };
            let flag = items
                .get(1)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            (val.trim(), flag)
        }
        _ => return AcisValue::Rejected("unexpected ACIS cell JSON type".into()),
    };

    if raw_val.is_empty() || matches!(raw_val, "M" | "S") || matches!(flag, "M" | "S") {
        return AcisValue::Missing;
    }
    if raw_val == "T" || flag == "T" {
        return AcisValue::Trace;
    }
    // Reject estimated/accumulated flags ('A', 'E') rather than settling on synthetic estimates.
    if !flag.is_empty() && !matches!(flag, " " | "T") {
        return AcisValue::Rejected(format!("unsupported ACIS data flag {flag:?}"));
    }
    match raw_val.parse::<f64>() {
        Ok(v) if v.is_finite() && (0.0..=max_inches).contains(&v) => AcisValue::Measured(v),
        Ok(v) => AcisValue::Rejected(format!("ACIS value {v} outside 0..={max_inches}")),
        Err(_) => AcisValue::Rejected(format!("malformed ACIS numeric value {raw_val:?}")),
    }
}

fn range_active(range: Option<&Vec<String>>, climate_date: Date) -> bool {
    let Some(bounds) = range else {
        return false;
    };
    let Some(end_str) = bounds.get(1) else {
        return false;
    };
    let Ok(end_date) = Date::parse(end_str, format_description!("[year]-[month]-[day]")) else {
        return false;
    };
    // Active if valid_daterange reaches within 14 days of the queried climate_date.
    end_date + time::Duration::days(14) >= climate_date
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    const FIXTURE: &str = r#"{
      "data": [
        {
          "meta": {
            "sids": ["14922 1", "MSP 3", "KMSP 5", "USW00014922 6"],
            "valid_daterange": [["1938-04-01", "2026-12-16"], ["1938-04-09", "2026-12-16"]]
          },
          "data": [["0.09", " ", " "], ["0.9", " ", " "]]
        },
        {
          "meta": {
            "sids": ["14733 1", "BUF 3", "KBUF 5"],
            "valid_daterange": [["1938-05-01", "2026-12-16"], ["1939-02-02", "2026-12-16"]]
          },
          "data": [["0.00", "T", " "], ["0.0", "T", " "]]
        },
        {
          "meta": {
            "sids": ["14739 1", "BOS 3", "KBOS 5"],
            "valid_daterange": [["1936-01-01", "2026-12-16"], ["1936-01-01", "2026-12-15"]]
          },
          "data": [["0.33", " ", " "], ["M", "M", " "]]
        },
        {
          "meta": {
            "sids": ["94728 1", "NYC 3", "KNYC 5"],
            "valid_daterange": [["1869-01-01", "2026-12-16"], ["1869-01-01", "2026-12-16"]]
          },
          "data": [["0.11", " ", " "], ["0.0", "T", " "]]
        }
      ]
    }"#;

    #[test]
    fn parses_live_acis_fixture_including_trace_missing_and_nyc() {
        let requested = ["KMSP", "KBUF", "KBOS", "KNYC"]
            .into_iter()
            .map(String::from)
            .collect();
        let rows = parse_multi_stn(FIXTURE, date!(2026 - 12 - 16), &requested).unwrap();
        assert_eq!(rows.len(), 4);

        assert_eq!(rows[0].station_id, "KMSP");
        assert_eq!(rows[0].precip, AcisValue::Measured(0.09));
        assert_eq!(rows[0].snow, AcisValue::Measured(0.9));
        assert!(rows[0].precip_active && rows[0].snow_active);

        assert_eq!(rows[1].station_id, "KBUF");
        assert_eq!(rows[1].precip, AcisValue::Trace);
        assert_eq!(rows[1].precip.settlement_inches(), Some(0.0));
        assert_eq!(rows[1].snow, AcisValue::Trace);
        assert_eq!(rows[1].snow.settlement_inches(), Some(0.0));

        assert_eq!(rows[2].station_id, "KBOS");
        assert_eq!(rows[2].precip, AcisValue::Measured(0.33));
        assert_eq!(rows[2].snow, AcisValue::Missing);
        assert_eq!(rows[2].snow.settlement_inches(), None);

        assert_eq!(rows[3].station_id, "KNYC");
        assert_eq!(rows[3].precip, AcisValue::Measured(0.11));
        assert_eq!(rows[3].snow, AcisValue::Trace);
    }

    #[test]
    fn rejects_out_of_bounds_and_accumulated_flags() {
        let json = r#"{
          "data": [
            {
              "meta": { "sids": ["KORD 5"] },
              "data": [["99.0", " ", " "], ["1.5", "A", " "]]
            }
          ]
        }"#;
        let requested = ["KORD".to_owned()].into_iter().collect();
        let rows = parse_multi_stn(json, date!(2026 - 12 - 16), &requested).unwrap();
        assert_eq!(rows[0].precip.status(), "rejected");
        assert_eq!(rows[0].snow.status(), "rejected");
        assert_eq!(rows[0].precip.settlement_inches(), None);
        assert_eq!(rows[0].snow.settlement_inches(), None);
    }
}
