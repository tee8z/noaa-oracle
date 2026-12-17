//! Read-only, bounded MRMS Pass2 hourly QPE collector probe. Prints extracted station
//! readings and metadata; never uploads, signs an outcome, or writes data.
use anyhow::{Result, ensure};
use daemon::{RateLimiter, XmlFetcher, get_coordinates_with_evidence};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use time::OffsetDateTime;

#[tokio::main]
async fn main() -> Result<()> {
    let wanted: BTreeSet<String> = std::env::args().skip(1).collect();
    ensure!(!wanted.is_empty(), "usage: audit_mrms ICAO_STATION [...]");
    let logger = slog::Logger::root(slog::Discard, slog::o!());
    let fetcher = Arc::new(XmlFetcher::new(
        logger,
        "noaa-oracle-data-audit/1.0",
        Arc::new(tokio::sync::Mutex::new(RateLimiter::new(
            3,
            Duration::from_secs(15),
        ))),
    )?);
    let (mut stations, _) = get_coordinates_with_evidence(fetcher.clone()).await?;
    stations.city_data.retain(|id, _| wanted.contains(id));
    ensure!(
        !stations.city_data.is_empty(),
        "none of the requested stations exist in the official catalog"
    );
    let mut output =
        daemon::mrms::collect(fetcher, &stations, OffsetDateTime::now_utc(), 2, None).await;
    // Omit base64 bodies from stdout summary for readability.
    for doc in output.sources.values_mut() {
        doc.body = format!("<{} base64 bytes>", doc.body.len());
    }
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}
