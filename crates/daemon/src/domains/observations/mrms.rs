//! Bulk collector for NOAA MRMS `MultiSensor_QPE_01H_Pass2_00.00` hourly QPE grids
//! from the public AWS Open Data bucket (`noaa-mrms-pds.s3.amazonaws.com`).
//!
//! Failures remain in the Parquet KV footer; they never block METAR publication.

use super::download_observations::sha256_hex;
use crate::{CityWeather, XmlFetcher};
use anyhow::Result;
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use noaa_oracle_core::mrms::{MrmsDomain, StationCoord, extract_stations_gz};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration as StdDuration,
};
use time::{Duration, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

/// Pass2 gauge-corrected MRMS hourly files consistently publish at ~:56 past the hour.
const PASS2_PUBLISH_LAG: Duration = Duration::minutes(58);
/// Bounded total time budget for MRMS collection per daemon run.
const COLLECTION_BUDGET: StdDuration = StdDuration::from_secs(3 * 60);
/// Bounded total compressed `.grib2.gz` evidence budget per observation snapshot (16 MiB).
const BODY_BUDGET: usize = 16 * 1024 * 1024;
/// Maximum MRMS hours to keep in the in-memory deduplication cache.
const MAX_CACHED_HOURS: usize = 256;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MrmsRow {
    pub station_id: String,
    pub domain: String,
    pub start: String,
    pub end: String,
    pub liquid_in: Option<f64>,
    pub grid_row: u32,
    pub grid_col: u32,
    pub status: String,
    pub reason: Option<String>,
    pub source_url: String,
    pub source_sha256: String,
    pub received_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MrmsSourceDocument {
    pub domain: String,
    pub start: String,
    pub end: String,
    pub source_url: String,
    pub received_at: String,
    /// Raw `.grib2.gz` bytes encoded as base64 (already gzip-compressed by NOAA).
    pub encoding: String,
    pub body: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MrmsIssue {
    pub domain: String,
    pub window_start: String,
    pub window_end: String,
    pub kind: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MrmsCollection {
    pub version: String,
    pub requested_at: String,
    pub completed_at: String,
    pub supported_stations: Vec<String>,
    pub rows: Vec<MrmsRow>,
    /// Keyed by SHA-256 of the raw `.grib2.gz` bytes.
    pub sources: BTreeMap<String, MrmsSourceDocument>,
    pub issues: Vec<MrmsIssue>,
}

/// Tracks `(domain, hour_end)` pairs already archived in an earlier observation file so
/// the same `.grib2.gz` is embedded once rather than duplicated across 4 overlapping runs.
#[derive(Default)]
pub struct PublishedHours {
    seen: Mutex<BTreeSet<(MrmsDomain, i64)>>,
}

impl PublishedHours {
    pub fn contains(&self, domain: MrmsDomain, hour_end: OffsetDateTime) -> bool {
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(domain, hour_end.unix_timestamp()))
    }

    pub fn insert(&self, domain: MrmsDomain, hour_end: OffsetDateTime) {
        let mut guard = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert((domain, hour_end.unix_timestamp()));
        while guard.len() > MAX_CACHED_HOURS {
            let Some(oldest) = guard.iter().next().copied() else {
                break;
            };
            guard.remove(&oldest);
        }
    }
}

#[async_trait]
trait Fetcher: Send + Sync {
    async fn get_bytes(&self, url: &str) -> Result<(u16, Vec<u8>)>;
}

#[async_trait]
impl Fetcher for XmlFetcher {
    async fn get_bytes(&self, url: &str) -> Result<(u16, Vec<u8>)> {
        Ok(self.fetch_mrms_bytes(url).await?)
    }
}

pub async fn collect(
    fetcher: Arc<XmlFetcher>,
    stations: &CityWeather,
    started_at: OffsetDateTime,
    hours: u32,
    published: Option<&PublishedHours>,
) -> MrmsCollection {
    collect_with(
        fetcher.as_ref(),
        stations,
        started_at,
        hours,
        COLLECTION_BUDGET,
        published,
    )
    .await
}

async fn collect_with(
    fetcher: &dyn Fetcher,
    stations: &CityWeather,
    started_at: OffsetDateTime,
    hours: u32,
    budget: StdDuration,
    published: Option<&PublishedHours>,
) -> MrmsCollection {
    let requested_at = OffsetDateTime::now_utc();
    let deadline = tokio::time::Instant::now() + budget;

    let mut by_domain: BTreeMap<MrmsDomain, Vec<StationCoord>> = BTreeMap::new();
    for (station_id, station) in &stations.city_data {
        let (Some(lat), Some(lon)) = (station.get_latitude(), station.get_longitude()) else {
            continue;
        };
        let (Ok(lat), Ok(lon)) = (lat.parse::<f64>(), lon.parse::<f64>()) else {
            continue;
        };
        if let Some(domain) = MrmsDomain::for_coords(lat, lon) {
            by_domain.entry(domain).or_default().push(StationCoord {
                station_id: station_id.clone(),
                latitude: lat,
                longitude: lon,
            });
        }
    }

    let mut supported: BTreeSet<String> = BTreeSet::new();
    for coords in by_domain.values() {
        for c in coords {
            supported.insert(c.station_id.clone());
        }
    }

    let mut output = MrmsCollection {
        version: "noaa-mrms-v1".into(),
        requested_at: requested_at.format(&Rfc3339).unwrap_or_default(),
        completed_at: String::new(),
        supported_stations: supported.into_iter().collect(),
        rows: Vec::new(),
        sources: BTreeMap::new(),
        issues: Vec::new(),
    };

    // Determine completed UTC hours eligible for Pass2 download (newest first).
    let latest_eligible = truncate_hour(started_at - PASS2_PUBLISH_LAG);
    let lookback = i64::from(hours.clamp(1, 96));
    let mut target_hours = Vec::new();
    for offset in 0..lookback {
        target_hours.push(latest_eligible - Duration::hours(offset));
    }

    let mut bytes_used = 0usize;
    'outer: for (domain, coords) in by_domain {
        for &hour_end in &target_hours {
            if published.is_some_and(|cache| cache.contains(domain, hour_end)) {
                continue;
            }
            let hour_start = hour_end - Duration::HOUR;
            let start_str = hour_start.format(&Rfc3339).unwrap_or_default();
            let end_str = hour_end.format(&Rfc3339).unwrap_or_default();

            if tokio::time::Instant::now() >= deadline || bytes_used >= BODY_BUDGET {
                output.issues.push(MrmsIssue {
                    domain: domain.as_str().into(),
                    window_start: start_str,
                    window_end: end_str,
                    kind: "budget".into(),
                    reason: "MRMS time or evidence-size budget exhausted".into(),
                });
                break 'outer;
            }

            let url = domain.pass2_hourly_url(hour_end);
            let fetched = tokio::time::timeout_at(deadline, fetcher.get_bytes(&url)).await;
            let (status, bytes) = match fetched {
                Ok(Ok(reply)) => reply,
                Ok(Err(error)) => {
                    output.issues.push(MrmsIssue {
                        domain: domain.as_str().into(),
                        window_start: start_str,
                        window_end: end_str,
                        kind: "transport".into(),
                        reason: format!("{url}: {error:#}"),
                    });
                    continue;
                }
                Err(_) => {
                    output.issues.push(MrmsIssue {
                        domain: domain.as_str().into(),
                        window_start: start_str,
                        window_end: end_str,
                        kind: "budget".into(),
                        reason: format!("{url}: MRMS deadline reached"),
                    });
                    break 'outer;
                }
            };

            if status == 404 {
                // Hour not yet published on S3; will be picked up on the next hourly run.
                output.issues.push(MrmsIssue {
                    domain: domain.as_str().into(),
                    window_start: start_str,
                    window_end: end_str,
                    kind: "not_published".into(),
                    reason: format!("{url}: HTTP 404 (not yet available)"),
                });
                continue;
            }
            if status != 200 {
                output.issues.push(MrmsIssue {
                    domain: domain.as_str().into(),
                    window_start: start_str,
                    window_end: end_str,
                    kind: "transport".into(),
                    reason: format!("{url}: HTTP {status}"),
                });
                continue;
            }

            if bytes_used + bytes.len() > BODY_BUDGET {
                output.issues.push(MrmsIssue {
                    domain: domain.as_str().into(),
                    window_start: start_str,
                    window_end: end_str,
                    kind: "budget".into(),
                    reason: "MRMS evidence-size budget exceeded".into(),
                });
                break 'outer;
            }
            bytes_used += bytes.len();

            let received_at = OffsetDateTime::now_utc();
            let received_str = received_at.format(&Rfc3339).unwrap_or_default();
            let hash = sha256_hex(&bytes);

            let parsed = match extract_stations_gz(&bytes, &coords) {
                Ok(grid) if grid.valid_end == hour_end => grid,
                Ok(grid) => {
                    output.issues.push(MrmsIssue {
                        domain: domain.as_str().into(),
                        window_start: start_str,
                        window_end: end_str,
                        kind: "response".into(),
                        reason: format!(
                            "{url}: GRIB2 reference time {} disagrees with requested {hour_end}",
                            grid.valid_end
                        ),
                    });
                    continue;
                }
                Err(error) => {
                    output.issues.push(MrmsIssue {
                        domain: domain.as_str().into(),
                        window_start: start_str,
                        window_end: end_str,
                        kind: "response".into(),
                        reason: format!("{url}: failed to decode MRMS GRIB2: {error:#}"),
                    });
                    continue;
                }
            };

            output
                .sources
                .entry(hash.clone())
                .or_insert_with(|| MrmsSourceDocument {
                    domain: domain.as_str().into(),
                    start: start_str.clone(),
                    end: end_str.clone(),
                    source_url: url.clone(),
                    received_at: received_str.clone(),
                    encoding: "grib2+gzip+base64".into(),
                    body: STANDARD.encode(&bytes),
                });

            for row in parsed.stations {
                output.rows.push(MrmsRow {
                    station_id: row.station_id,
                    domain: domain.as_str().into(),
                    start: start_str.clone(),
                    end: end_str.clone(),
                    liquid_in: row.liquid_in,
                    grid_row: row.grid_row,
                    grid_col: row.grid_col,
                    status: row.status.into(),
                    reason: row.reason,
                    source_url: url.clone(),
                    source_sha256: hash.clone(),
                    received_at: received_str.clone(),
                });
            }

            if let Some(cache) = published {
                cache.insert(domain, hour_end);
            }
        }
    }

    output.completed_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default();
    output
}

fn truncate_hour(dt: OffsetDateTime) -> OffsetDateTime {
    let utc = dt.to_offset(UtcOffset::UTC);
    utc.replace_minute(0)
        .and_then(|t| t.replace_second(0))
        .and_then(|t| t.replace_nanosecond(0))
        .unwrap_or(utc)
}
