//! Bulk collector for NOAA Regional Climate Center ACIS (`MultiStnData`) daily climate
//! precipitation (`pcpn`) and human-verified snowfall (`snow`).
//!
//! Fetches the entire US METAR station catalog in <= 3 JSON POST requests per completed
//! UTC calendar date (~35 KiB gzipped), avoiding `api.weather.gov` rate limits completely.
//! Failures remain in the Parquet KV footer; they never block METAR publication.

use super::download_observations::sha256_hex;
use crate::{CityWeather, XmlFetcher};
use anyhow::Result;
use async_compression::tokio::bufread::GzipEncoder;
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use noaa_oracle_core::acis::parse_multi_stn;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration as StdDuration,
};
use time::{Date, Duration, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use tokio::io::AsyncReadExt;

pub const ACIS_MULTI_STN_URL: &str = "https://data.rcc-acis.org/MultiStnData";
const CHUNK_SIZE: usize = 1_000;
const COLLECTION_BUDGET: StdDuration = StdDuration::from_secs(3 * 60);
const BODY_BUDGET: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcisRow {
    pub station_id: String,
    /// Climate calendar date (`YYYY-MM-DD`).
    pub climate_date: String,
    pub precip_in: Option<f64>,
    pub precip_trace: bool,
    pub precip_status: String,
    pub precip_reason: Option<String>,
    pub snow_in: Option<f64>,
    pub snow_trace: bool,
    pub snow_status: String,
    pub snow_reason: Option<String>,
    pub source_url: String,
    pub source_sha256: String,
    pub received_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcisSourceDocument {
    pub climate_date: String,
    pub source_url: String,
    pub requested_stations: Vec<String>,
    pub received_at: String,
    pub encoding: String,
    pub body: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcisIssue {
    pub climate_date: String,
    pub station_ids: Vec<String>,
    pub kind: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcisCollection {
    pub version: String,
    pub requested_at: String,
    pub completed_at: String,
    /// Stations whose ACIS `valid_daterange` shows active daily precip reporting.
    pub precip_stations: Vec<String>,
    /// Stations whose ACIS `valid_daterange` shows active daily snowfall reporting.
    pub snow_stations: Vec<String>,
    pub rows: Vec<AcisRow>,
    /// Keyed by SHA-256 of the raw received UTF-8 JSON body.
    pub sources: BTreeMap<String, AcisSourceDocument>,
    pub issues: Vec<AcisIssue>,
}

#[async_trait]
trait Fetcher: Send + Sync {
    async fn post_json(&self, url: &str, payload: String) -> Result<(u16, String)>;
}

#[async_trait]
impl Fetcher for XmlFetcher {
    async fn post_json(&self, url: &str, payload: String) -> Result<(u16, String)> {
        Ok(self.post_acis_json(url, payload).await?)
    }
}

pub async fn collect(
    fetcher: Arc<XmlFetcher>,
    stations: &CityWeather,
    started_at: OffsetDateTime,
    hours: u32,
) -> AcisCollection {
    collect_with(
        fetcher.as_ref(),
        stations,
        started_at,
        hours,
        COLLECTION_BUDGET,
    )
    .await
}

async fn collect_with(
    fetcher: &dyn Fetcher,
    stations: &CityWeather,
    started_at: OffsetDateTime,
    hours: u32,
    budget: StdDuration,
) -> AcisCollection {
    let requested_at = OffsetDateTime::now_utc();
    let deadline = tokio::time::Instant::now() + budget;

    let mut station_ids: Vec<String> = stations.city_data.keys().cloned().collect();
    station_ids.sort();
    station_ids.dedup();

    // Query at least yesterday and 2 days ago (catching AK/HI latency and morning CLI corrections),
    // and expand proportionally when running `--backfill-hours`.
    let days_back = i64::from(hours.div_ceil(24)).clamp(2, 7);
    let today = started_at.to_offset(UtcOffset::UTC).date();
    let dates: Vec<Date> = (1..=days_back).map(|d| today - Duration::days(d)).collect();

    let mut output = AcisCollection {
        version: "rcc-acis-v1".into(),
        requested_at: requested_at.format(&Rfc3339).unwrap_or_default(),
        completed_at: String::new(),
        precip_stations: Vec::new(),
        snow_stations: Vec::new(),
        rows: Vec::new(),
        sources: BTreeMap::new(),
        issues: Vec::new(),
    };

    let mut precip_active = BTreeSet::new();
    let mut snow_active = BTreeSet::new();
    let mut bytes_used = 0usize;

    'outer: for climate_date in dates {
        let date_str = climate_date.to_string();
        for chunk in station_ids.chunks(CHUNK_SIZE) {
            if tokio::time::Instant::now() >= deadline || bytes_used >= BODY_BUDGET {
                output.issues.push(AcisIssue {
                    climate_date: date_str.clone(),
                    station_ids: chunk.to_vec(),
                    kind: "budget".into(),
                    reason: "ACIS time or evidence-size budget exhausted".into(),
                });
                break 'outer;
            }
            let payload = serde_json::json!({
                "sids": chunk,
                "date": date_str,
                "meta": ["sids", "name", "state", "valid_daterange"],
                "elems": [
                    {"name": "pcpn", "add": "f,s"},
                    {"name": "snow", "add": "f,s"},
                ]
            })
            .to_string();

            let fetched =
                tokio::time::timeout_at(deadline, fetcher.post_json(ACIS_MULTI_STN_URL, payload))
                    .await;
            let (status, body) = match fetched {
                Ok(Ok(reply)) => reply,
                Ok(Err(error)) => {
                    output.issues.push(AcisIssue {
                        climate_date: date_str.clone(),
                        station_ids: chunk.to_vec(),
                        kind: "transport".into(),
                        reason: format!("ACIS request failed: {error:#}"),
                    });
                    continue;
                }
                Err(_) => {
                    output.issues.push(AcisIssue {
                        climate_date: date_str.clone(),
                        station_ids: chunk.to_vec(),
                        kind: "budget".into(),
                        reason: "ACIS request deadline reached".into(),
                    });
                    break 'outer;
                }
            };

            if bytes_used + body.len() > BODY_BUDGET {
                output.issues.push(AcisIssue {
                    climate_date: date_str.clone(),
                    station_ids: chunk.to_vec(),
                    kind: "budget".into(),
                    reason: "ACIS evidence-size budget exceeded".into(),
                });
                break 'outer;
            }
            bytes_used += body.len();

            if status != 200 {
                output.issues.push(AcisIssue {
                    climate_date: date_str.clone(),
                    station_ids: chunk.to_vec(),
                    kind: "transport".into(),
                    reason: format!("ACIS returned HTTP {status}"),
                });
                continue;
            }

            let received_str = OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .unwrap_or_default();
            let hash = sha256_hex(body.as_bytes());

            let chunk_set: BTreeSet<String> = chunk.iter().cloned().collect();
            let parsed = match parse_multi_stn(&body, climate_date, &chunk_set) {
                Ok(rows) => rows,
                Err(error) => {
                    output.issues.push(AcisIssue {
                        climate_date: date_str.clone(),
                        station_ids: chunk.to_vec(),
                        kind: "response".into(),
                        reason: format!("ACIS parse error: {error:#}"),
                    });
                    continue;
                }
            };

            let mut compressed = Vec::new();
            if GzipEncoder::new(body.as_bytes())
                .read_to_end(&mut compressed)
                .await
                .is_err()
            {
                output.issues.push(AcisIssue {
                    climate_date: date_str.clone(),
                    station_ids: chunk.to_vec(),
                    kind: "response".into(),
                    reason: "failed to gzip ACIS response".into(),
                });
                continue;
            }

            output
                .sources
                .entry(hash.clone())
                .or_insert_with(|| AcisSourceDocument {
                    climate_date: date_str.clone(),
                    source_url: ACIS_MULTI_STN_URL.into(),
                    requested_stations: chunk.to_vec(),
                    received_at: received_str.clone(),
                    encoding: "gzip+base64".into(),
                    body: STANDARD.encode(compressed),
                });

            for row in parsed {
                if row.precip_active {
                    precip_active.insert(row.station_id.clone());
                }
                if row.snow_active {
                    snow_active.insert(row.station_id.clone());
                }
                output.rows.push(AcisRow {
                    station_id: row.station_id,
                    climate_date: date_str.clone(),
                    precip_in: row.precip.settlement_inches(),
                    precip_trace: row.precip.is_trace(),
                    precip_status: row.precip.status().into(),
                    precip_reason: row.precip.reason(),
                    snow_in: row.snow.settlement_inches(),
                    snow_trace: row.snow.is_trace(),
                    snow_status: row.snow.status().into(),
                    snow_reason: row.snow.reason(),
                    source_url: ACIS_MULTI_STN_URL.into(),
                    source_sha256: hash.clone(),
                    received_at: received_str.clone(),
                });
            }
        }
    }

    output.precip_stations = precip_active.into_iter().collect();
    output.snow_stations = snow_active.into_iter().collect();
    output.completed_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default();
    output
}
