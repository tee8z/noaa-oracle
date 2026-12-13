//! Publishing data files: upload to the oracle and archive to S3.
//!
//! Each file is `{dataset}_{rfc3339 UTC}.parquet` under
//! `{data_dir}/{YYYY-MM-DD}/`. A successful upload writes a `.uploaded`
//! marker beside it and a successful archive an `.archived` marker, so a
//! file whose publication failed is retried on the next run and a file is
//! deleted only after it is fully published and older than the retention
//! period. A file that is not complete parquet can never be accepted, so it
//! is set aside as `.invalid` rather than retried; set-aside files and
//! `.partial` files from interrupted writes are removed after the retention
//! period.
//!
//! Uploads are the raw parquet bytes, signed with NIP-98 over the exact
//! request URL, method, and body hash by the daemon's key.

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use nostr::{
    event::{FinalizeEvent, IntoEventBuilder},
    key::Keys,
    nips::nip98::{HttpData, HttpMethod, Sha256Hash},
};
use reqwest::{Client, StatusCode, Url, header};
use sha2::{Digest, Sha256};
use slog::{Logger, info, warn};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use time::{Date, OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{S3Storage, keys::npub, parquet_file::PARTIAL};

const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Must match the oracle's `MAX_UPLOAD_BYTES` limit (128 MiB).
const MAX_UPLOAD_BYTES: u64 = 128 * 1024 * 1024;
const UPLOADED: &str = "uploaded";
const ARCHIVED: &str = "archived";
const INVALID: &str = "invalid";
const PARQUET_MAGIC: &[u8] = b"PAR1";

/// A data file ready to publish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artifact {
    pub path: PathBuf,
    /// `{dataset}_{rfc3339}.parquet`; the oracle's file name.
    pub name: String,
    pub generated_at: OffsetDateTime,
}

impl Artifact {
    /// Reads the name back from a path, if it is one of ours.
    pub fn from_path(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?.to_owned();
        let stem = name.strip_suffix(".parquet")?;
        let (_, timestamp) = stem.split_once('_')?;
        let generated_at = OffsetDateTime::parse(timestamp, &Rfc3339).ok()?;
        Some(Self {
            path: path.to_owned(),
            name,
            generated_at,
        })
    }

    fn marker(&self, kind: &str) -> PathBuf {
        let mut marker = self.path.clone().into_os_string();
        marker.push(format!(".{kind}"));
        PathBuf::from(marker)
    }

    fn has(&self, kind: &str) -> bool {
        self.marker(kind).exists()
    }

    async fn mark(&self, kind: &str) -> Result<(), PublishError> {
        let marker = self.marker(kind);
        tokio::task::spawn_blocking(move || noaa_oracle_core::fs::write_atomic(&marker, b""))
            .await
            .map_err(|err| PublishError::Marker(io::Error::other(err)))?
            .map_err(PublishError::Marker)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error("reading {path} failed")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("upload request failed")]
    Request(#[source] reqwest::Error),
    #[error(
        "the oracle refused the daemon's signature ({status}); add {npub} to the oracle's uploader_pubkeys and make base_url equal its remote_url"
    )]
    Unauthorized { status: StatusCode, npub: String },
    #[error("the oracle rejected {name}: {status} {body}")]
    Rejected {
        name: String,
        status: StatusCode,
        body: String,
    },
    #[error("the oracle is unavailable ({status}); will retry")]
    Unavailable { status: StatusCode },
    #[error("archiving to S3 failed: {0}")]
    Archive(String),
    #[error("writing a publication marker failed")]
    Marker(#[source] io::Error),
    #[error("{name} is not a complete parquet file; set it aside as {name}.{INVALID}")]
    Incomplete { name: String },
    #[error(
        "{name} is {size} bytes, exceeding the {limit}-byte upload limit; set it aside as {name}.{INVALID}"
    )]
    TooLarge { name: String, size: u64, limit: u64 },
    #[error("setting aside an incomplete file failed")]
    SetAside(#[source] io::Error),
    #[error("signing the upload failed: {0}")]
    Sign(String),
}

pub struct Publisher {
    client: Client,
    base_url: Url,
    keys: Keys,
    s3: Option<S3Storage>,
    logger: Logger,
}

impl Publisher {
    pub fn new(
        base_url: Url,
        keys: Keys,
        s3: Option<S3Storage>,
        logger: Logger,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: Client::builder()
                .timeout(UPLOAD_TIMEOUT)
                .connect_timeout(Duration::from_secs(15))
                .build()?,
            base_url,
            keys,
            s3,
            logger,
        })
    }

    /// Uploads and archives `artifact`, skipping steps already done.
    pub async fn publish(&self, artifact: &Artifact) -> Result<(), PublishError> {
        if !artifact.has(UPLOADED) {
            self.upload(artifact).await?;
            artifact.mark(UPLOADED).await?;
            info!(self.logger, "uploaded {} to the oracle", artifact.name);
        }
        if let Some(s3) = &self.s3
            && !artifact.has(ARCHIVED)
        {
            s3.upload_parquet(
                &artifact.path,
                &artifact.generated_at.date().to_string(),
                &artifact.name,
            )
            .await
            .map_err(|error| PublishError::Archive(format!("{error:#}")))?;
            artifact.mark(ARCHIVED).await?;
        }
        Ok(())
    }

    fn is_published(&self, artifact: &Artifact) -> bool {
        artifact.has(UPLOADED) && (self.s3.is_none() || artifact.has(ARCHIVED))
    }

    async fn upload(&self, artifact: &Artifact) -> Result<(), PublishError> {
        let meta = tokio::fs::metadata(&artifact.path)
            .await
            .map_err(|source| PublishError::Read {
                path: artifact.path.clone(),
                source,
            })?;
        if meta.len() > MAX_UPLOAD_BYTES {
            tokio::fs::rename(&artifact.path, artifact.marker(INVALID))
                .await
                .map_err(PublishError::SetAside)?;
            return Err(PublishError::TooLarge {
                name: artifact.name.clone(),
                size: meta.len(),
                limit: MAX_UPLOAD_BYTES,
            });
        }
        let body = tokio::fs::read(&artifact.path)
            .await
            .map_err(|source| PublishError::Read {
                path: artifact.path.clone(),
                source,
            })?;
        // A file cut short mid-write, as by a restart before data files were
        // renamed into place, would be rejected on every run.
        if !is_complete_parquet(&body) {
            tokio::fs::rename(&artifact.path, artifact.marker(INVALID))
                .await
                .map_err(PublishError::SetAside)?;
            return Err(PublishError::Incomplete {
                name: artifact.name.clone(),
            });
        }
        let url = self
            .base_url
            .join(&format!("file/{}", artifact.name))
            .map_err(|_| PublishError::Rejected {
                name: artifact.name.clone(),
                status: StatusCode::BAD_REQUEST,
                body: String::from("file name does not form a URL"),
            })?;
        let authorization = self.authorization(&url, &body)?;
        let response = self
            .client
            .post(url)
            .header(header::CONTENT_TYPE, "application/vnd.apache.parquet")
            .header(header::AUTHORIZATION, authorization)
            .body(body)
            .send()
            .await
            .map_err(PublishError::Request)?;
        let status = response.status();
        match status {
            status if status.is_success() => Ok(()),
            // Already published by an earlier attempt whose reply was lost.
            StatusCode::CONFLICT => Ok(()),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(PublishError::Unauthorized {
                status,
                npub: npub(&self.keys),
            }),
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => {
                Err(PublishError::Unavailable { status })
            }
            status if status.is_server_error() => Err(PublishError::Unavailable { status }),
            status => {
                let body: String = response
                    .text()
                    .await
                    .unwrap_or_default()
                    .chars()
                    .take(512)
                    .collect();
                if matches!(
                    status,
                    StatusCode::BAD_REQUEST
                        | StatusCode::PAYLOAD_TOO_LARGE
                        | StatusCode::UNPROCESSABLE_ENTITY
                ) {
                    let _ = tokio::fs::rename(&artifact.path, artifact.marker(INVALID)).await;
                }
                Err(PublishError::Rejected {
                    name: artifact.name.clone(),
                    status,
                    body,
                })
            }
        }
    }

    /// `Nostr <base64 event>` over the URL, `POST`, and the body hash. Each
    /// call signs anew. The event id covers `created_at` in whole seconds,
    /// so the oracle treats a repeat of the same upload within one second
    /// as a replay; retries happen on the next run.
    fn authorization(&self, url: &Url, body: &[u8]) -> Result<String, PublishError> {
        let payload = Sha256Hash::from_byte_array(Sha256::digest(body).into());
        let event = HttpData::new(url.clone(), HttpMethod::POST)
            .payload(payload)
            .into_event_builder()
            .finalize(&self.keys)
            .map_err(|error| PublishError::Sign(error.to_string()))?;
        let json =
            serde_json::to_string(&event).map_err(|error| PublishError::Sign(error.to_string()))?;
        Ok(format!("Nostr {}", BASE64.encode(json)))
    }

    /// Retries files an earlier run could not publish. Returns how many are
    /// still unpublished.
    pub async fn publish_pending(&self, data_dir: &Path) -> usize {
        let mut failed = 0;
        for artifact in artifacts(data_dir) {
            if self.is_published(&artifact) {
                continue;
            }
            if let Err(error) = self.publish(&artifact).await {
                failed += 1;
                warn!(
                    self.logger,
                    "republishing {} failed: {:#}",
                    artifact.name,
                    anyhow::Error::from(error)
                );
            }
        }
        failed
    }

    /// Deletes fully published files older than `retention`, with their
    /// markers, and removes emptied date directories.
    pub fn prune(&self, data_dir: &Path, retention: Duration, now: OffsetDateTime) -> usize {
        let cutoff = now - retention;
        let mut removed = 0;
        for artifact in artifacts(data_dir) {
            if artifact.generated_at >= cutoff || !self.is_published(&artifact) {
                continue;
            }
            for path in [
                artifact.path.clone(),
                artifact.marker(UPLOADED),
                artifact.marker(ARCHIVED),
                artifact.marker("quality.json"),
            ] {
                let _ = std::fs::remove_file(path);
            }
            removed += 1;
            if let Some(parent) = artifact.path.parent() {
                // Only succeeds when the directory is empty.
                let _ = std::fs::remove_dir(parent);
            }
        }
        // Failed collection runs have no parquet artifact. Bound their local
        // evidence lifetime with the same configured retention as published data.
        prune_orphan_quality_audits(data_dir, cutoff);
        prune_unpublishable(data_dir, cutoff);
        removed
    }
}

fn is_complete_parquet(body: &[u8]) -> bool {
    body.len() >= 2 * PARQUET_MAGIC.len()
        && body.starts_with(PARQUET_MAGIC)
        && body.ends_with(PARQUET_MAGIC)
}

/// Removes `.partial` files left by interrupted writes and `.invalid` files
/// set aside by the publisher once their run is older than `cutoff`.
fn prune_unpublishable(data_dir: &Path, cutoff: OffsetDateTime) {
    let Ok(days) = std::fs::read_dir(data_dir) else {
        return;
    };
    for day in days.filter_map(Result::ok) {
        let Ok(files) = std::fs::read_dir(day.path()) else {
            continue;
        };
        for entry in files.filter_map(Result::ok) {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(original_name) = [PARTIAL, INVALID]
                .iter()
                .find_map(|suffix| name.strip_suffix(&format!(".{suffix}")))
            else {
                continue;
            };
            let Some(artifact) = Artifact::from_path(&path.with_file_name(original_name)) else {
                continue;
            };
            if artifact.generated_at < cutoff {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn prune_orphan_quality_audits(data_dir: &Path, cutoff: OffsetDateTime) {
    let Ok(days) = std::fs::read_dir(data_dir) else {
        return;
    };
    for day in days.filter_map(Result::ok) {
        let Ok(files) = std::fs::read_dir(day.path()) else {
            continue;
        };
        for entry in files.filter_map(Result::ok) {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(original_name) = name.strip_suffix(".quality.json") else {
                continue;
            };
            let original_path = path.with_file_name(original_name);
            let Some(artifact) = Artifact::from_path(&original_path) else {
                continue;
            };
            if !original_path.exists() && artifact.generated_at < cutoff {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Every data file under `{data_dir}/{YYYY-MM-DD}/`.
fn artifacts(data_dir: &Path) -> Vec<Artifact> {
    let date = time::macros::format_description!("[year]-[month]-[day]");
    let Ok(days) = std::fs::read_dir(data_dir) else {
        return vec![];
    };
    let mut found: Vec<Artifact> = days
        .filter_map(Result::ok)
        .filter(|day| {
            day.file_name()
                .to_str()
                .is_some_and(|name| Date::parse(name, &date).is_ok())
        })
        .filter_map(|day| std::fs::read_dir(day.path()).ok())
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|file| Artifact::from_path(&file.path()))
        .collect();
    found.sort_by_key(|artifact| artifact.generated_at);
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{event::Event, nips::nip98::HttpData};

    fn logger() -> Logger {
        Logger::root(slog::Discard, slog::o!())
    }

    fn publisher(keys: Keys) -> Publisher {
        Publisher::new(
            Url::parse("https://oracle.test").unwrap(),
            keys,
            None,
            logger(),
        )
        .unwrap()
    }

    #[test]
    fn orphan_quality_evidence_obeys_retention_but_pending_publications_keep_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let day = directory.path().join("2030-01-01");
        std::fs::create_dir(&day).unwrap();
        let old = day.join("observations_2030-01-01T00:00:00Z.parquet.quality.json");
        let recent = day.join("observations_2030-01-01T10:00:00Z.parquet.quality.json");
        let pending = day.join("observations_2030-01-01T01:00:00Z.parquet");
        let pending_audit = day.join("observations_2030-01-01T01:00:00Z.parquet.quality.json");
        for path in [&old, &recent, &pending, &pending_audit] {
            std::fs::write(path, b"evidence").unwrap();
        }
        prune_orphan_quality_audits(
            directory.path(),
            OffsetDateTime::parse("2030-01-01T05:00:00Z", &Rfc3339).unwrap(),
        );
        assert!(!old.exists());
        assert!(recent.exists());
        assert!(pending_audit.exists());
    }

    #[test]
    fn uploads_are_signed_over_the_url_method_and_body() {
        let keys = Keys::generate();
        let publisher = publisher(keys.clone());
        let url = Url::parse("https://oracle.test/file/observations_2030-01-01T00:00:00Z.parquet")
            .unwrap();
        let body = b"PAR1 rows PAR1";
        let header = publisher.authorization(&url, body).unwrap();
        let json = BASE64
            .decode(header.strip_prefix("Nostr ").unwrap())
            .unwrap();
        let event: Event = serde_json::from_slice(&json).unwrap();
        event.verify().unwrap();
        assert_eq!(event.pubkey, keys.public_key());
        let signed = HttpData::try_from(event.tags.to_vec()).unwrap();
        assert_eq!(signed.url, url);
        assert_eq!(signed.method, HttpMethod::POST);
        assert_eq!(
            signed.payload,
            Some(Sha256Hash::from_byte_array(Sha256::digest(body).into()))
        );
        assert_ne!(
            publisher.authorization(&url, body).unwrap(),
            header,
            "each call produces a new signature"
        );
    }

    #[test]
    fn only_published_files_older_than_retention_are_pruned() {
        let directory = tempfile::tempdir().unwrap();
        let day = directory.path().join("2030-01-01");
        std::fs::create_dir_all(&day).unwrap();
        let old = day.join("observations_2030-01-01T00:00:00Z.parquet");
        let unpublished = day.join("forecasts_2030-01-01T00:00:00Z.parquet");
        std::fs::write(&old, b"x").unwrap();
        std::fs::write(&unpublished, b"x").unwrap();
        std::fs::write(
            day.join("observations_2030-01-01T00:00:00Z.parquet.uploaded"),
            b"",
        )
        .unwrap();
        std::fs::write(day.join("notes.txt"), b"").unwrap();
        let publisher = publisher(Keys::generate());
        let now = time::macros::datetime!(2030-01-10 00:00 UTC);
        assert_eq!(
            publisher.prune(directory.path(), Duration::from_secs(86400), now),
            1
        );
        assert!(!old.exists());
        assert!(unpublished.exists(), "unpublished files are kept for retry");
        let recent = time::macros::datetime!(2030-01-01 12:00 UTC);
        std::fs::write(
            day.join("forecasts_2030-01-01T00:00:00Z.parquet.uploaded"),
            b"",
        )
        .unwrap();
        assert_eq!(
            publisher.prune(directory.path(), Duration::from_secs(7 * 86400), recent),
            0,
            "files inside the retention period stay"
        );
    }

    #[test]
    fn artifacts_are_read_back_from_their_names() {
        let artifact = Artifact::from_path(Path::new(
            "/d/2030-01-01/forecasts_2030-01-01T05:00:00.5Z.parquet",
        ))
        .unwrap();
        assert_eq!(artifact.name, "forecasts_2030-01-01T05:00:00.5Z.parquet");
        assert!(Artifact::from_path(Path::new("/d/x.parquet.uploaded")).is_none());
        assert!(Artifact::from_path(Path::new("/d/forecasts_nope.parquet")).is_none());
    }

    #[tokio::test]
    async fn incomplete_files_are_set_aside_instead_of_retried() {
        let directory = tempfile::tempdir().unwrap();
        let day = directory.path().join("2030-01-01");
        std::fs::create_dir_all(&day).unwrap();
        let truncated = day.join("forecasts_2030-01-01T00:00:00Z.parquet");
        std::fs::write(&truncated, b"PAR1 rows cut short").unwrap();
        let publisher = publisher(Keys::generate());
        assert_eq!(publisher.publish_pending(directory.path()).await, 1);
        assert!(!truncated.exists());
        assert!(
            day.join("forecasts_2030-01-01T00:00:00Z.parquet.invalid")
                .exists(),
            "the file is kept for inspection"
        );
        assert_eq!(
            publisher.publish_pending(directory.path()).await,
            0,
            "a set-aside file is not retried"
        );
    }

    #[test]
    fn interrupted_and_set_aside_files_are_pruned_after_retention() {
        let directory = tempfile::tempdir().unwrap();
        let day = directory.path().join("2030-01-01");
        std::fs::create_dir_all(&day).unwrap();
        let old_partial = day.join("forecasts_2030-01-01T00:00:00Z.parquet.partial");
        let old_invalid = day.join("forecasts_2030-01-01T01:00:00Z.parquet.invalid");
        let recent_partial = day.join("forecasts_2030-01-01T10:00:00Z.parquet.partial");
        for path in [&old_partial, &old_invalid, &recent_partial] {
            std::fs::write(path, b"PAR1").unwrap();
        }
        let publisher = publisher(Keys::generate());
        let now = time::macros::datetime!(2030-01-01 12:00 UTC);
        publisher.prune(directory.path(), Duration::from_secs(4 * 3600), now);
        assert!(!old_partial.exists());
        assert!(!old_invalid.exists());
        assert!(recent_partial.exists(), "a write in progress is untouched");
    }

    #[tokio::test]
    async fn permanent_413_rejections_are_set_aside_instead_of_retried_forever() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 9\r\nConnection: close\r\n\r\ntoo large",
                )
                .await;
        });

        let directory = tempfile::tempdir().unwrap();
        let day = directory.path().join("2030-01-01");
        std::fs::create_dir_all(&day).unwrap();
        let file = day.join("forecasts_2030-01-01T00:00:00Z.parquet");
        std::fs::write(&file, b"PAR1bodyPAR1").unwrap();

        let publisher = Publisher::new(
            Url::parse(&format!("http://{addr}")).unwrap(),
            Keys::generate(),
            None,
            logger(),
        )
        .unwrap();
        assert_eq!(publisher.publish_pending(directory.path()).await, 1);
        assert!(!file.exists());
        assert!(
            day.join("forecasts_2030-01-01T00:00:00Z.parquet.invalid")
                .exists()
        );
        assert_eq!(publisher.publish_pending(directory.path()).await, 0);
        server.await.unwrap();
    }

    #[test]
    fn constants_parquet_magic_and_exact_cutoff_boundaries() {
        assert_eq!(MAX_UPLOAD_BYTES, 134_217_728);
        assert!(!is_complete_parquet(b"PAR1"));
        assert!(is_complete_parquet(b"PAR1PAR1"));
        assert!(is_complete_parquet(b"PAR1xPAR1"));

        let directory = tempfile::tempdir().unwrap();
        let day = directory.path().join("2030-01-01");
        std::fs::create_dir_all(&day).unwrap();
        let cutoff = OffsetDateTime::parse("2030-01-01T05:00:00Z", &Rfc3339).unwrap();
        let boundary_partial = day.join("forecasts_2030-01-01T05:00:00Z.parquet.partial");
        let boundary_audit = day.join("observations_2030-01-01T05:00:00Z.parquet.quality.json");
        std::fs::write(&boundary_partial, b"PAR1").unwrap();
        std::fs::write(&boundary_audit, b"{}").unwrap();

        prune_unpublishable(directory.path(), cutoff);
        prune_orphan_quality_audits(directory.path(), cutoff);
        assert!(boundary_partial.exists(), "equal to cutoff must stay");
        assert!(boundary_audit.exists(), "equal to cutoff must stay");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn upload_checks_exact_max_upload_bytes_boundary_before_reading() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let day = directory.path().join("2030-01-01");
        std::fs::create_dir_all(&day).unwrap();

        let at_limit = day.join("forecasts_2030-01-01T00:00:00Z.parquet");
        let f1 = std::fs::File::create(&at_limit).unwrap();
        f1.set_len(MAX_UPLOAD_BYTES).unwrap();
        drop(f1);
        std::fs::set_permissions(&at_limit, std::fs::Permissions::from_mode(0o000)).unwrap();

        let over_limit = day.join("forecasts_2030-01-01T01:00:00Z.parquet");
        let f2 = std::fs::File::create(&over_limit).unwrap();
        f2.set_len(MAX_UPLOAD_BYTES + 1).unwrap();
        drop(f2);
        std::fs::set_permissions(&over_limit, std::fs::Permissions::from_mode(0o000)).unwrap();

        let publisher = publisher(Keys::generate());
        let at_artifact = Artifact::from_path(&at_limit).unwrap();
        let over_artifact = Artifact::from_path(&over_limit).unwrap();

        let at_res = publisher.upload(&at_artifact).await;
        std::fs::set_permissions(&at_limit, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(at_res, Err(PublishError::Read { .. })));

        let over_res = publisher.upload(&over_artifact).await;
        let over_invalid = over_artifact.marker(INVALID);
        if over_invalid.exists() {
            let _ = std::fs::set_permissions(&over_invalid, std::fs::Permissions::from_mode(0o600));
        }
        assert!(matches!(over_res, Err(PublishError::TooLarge { .. })));
    }

    #[tokio::test]
    async fn server_error_returns_unavailable_for_retry() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy",
                )
                .await;
        });

        let directory = tempfile::tempdir().unwrap();
        let day = directory.path().join("2030-01-01");
        std::fs::create_dir_all(&day).unwrap();
        let file = day.join("forecasts_2030-01-01T00:00:00Z.parquet");
        std::fs::write(&file, b"PAR1bodyPAR1").unwrap();
        let artifact = Artifact::from_path(&file).unwrap();

        let publisher = Publisher::new(
            Url::parse(&format!("http://{addr}")).unwrap(),
            Keys::generate(),
            None,
            logger(),
        )
        .unwrap();
        assert!(matches!(
            publisher.upload(&artifact).await,
            Err(PublishError::Unavailable {
                status: StatusCode::SERVICE_UNAVAILABLE
            })
        ));
        assert!(file.exists(), "5xx must not be set aside as invalid");
        server.await.unwrap();
    }
}
