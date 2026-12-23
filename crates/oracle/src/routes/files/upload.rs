//! Data upload from the daemon. The uploaded files decide attested
//! outcomes, so only allowlisted uploaders may publish, files are never
//! replaced once published, and a file becomes visible to queries only
//! after it is completely written.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use log::{error, info};
use serde_json::json;
use std::{io, path::Path as FsPath, sync::Arc};
use tokio::{fs, io::AsyncWriteExt};
use uuid::Uuid;

use crate::{
    AppState,
    auth::SignedUploader,
    file_access::{FileKind, ParquetFileName},
};

/// Every parquet file starts and ends with this magic.
const PARQUET_MAGIC: &[u8] = b"PAR1";

#[utoipa::path(
    post,
    path = "/file/{file_name}",
    params(
         ("file_name" = String, Path, description = "`observations_<rfc3339>.parquet`, `forecasts_<rfc3339>.parquet` or `storms_<rfc3339>.parquet`"),
    ),
    request_body(content = Vec<u8>, content_type = "application/vnd.apache.parquet"),
    responses(
        (status = CREATED, description = "Stored the file and started processing"),
        (status = BAD_REQUEST, description = "Invalid file name or not a parquet file"),
        (status = UNAUTHORIZED, description = "Missing or invalid NIP-98 authorization"),
        (status = FORBIDDEN, description = "Signer is not an allowed uploader"),
        (status = CONFLICT, description = "A file with this name was already published"),
        (status = INTERNAL_SERVER_ERROR, description = "Failed to store the file"),
    ))]
pub async fn upload(
    State(state): State<Arc<AppState>>,
    Path(file_name): Path<String>,
    SignedUploader(signed): SignedUploader,
) -> Response {
    // Only the daemon's naming scheme is accepted; the name selects the
    // date directory and is later interpolated into DuckDB queries.
    let file = match ParquetFileName::parse(&file_name) {
        Ok(file) => file,
        Err(error) => return reject(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let body = &signed.body;
    if body.len() < 2 * PARQUET_MAGIC.len()
        || !body.starts_with(PARQUET_MAGIC)
        || !body.ends_with(PARQUET_MAGIC)
    {
        return reject(StatusCode::BAD_REQUEST, "body is not a parquet file");
    }
    let directory = state.weather_dir.join(file.generated_at.date().to_string());
    let target = directory.join(file.to_string());
    match publish(&directory, &target, body).await {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return reject(StatusCode::CONFLICT, "file was already published");
        }
        Err(error) => {
            error!("failed to store {}: {error}", target.display());
            return reject(StatusCode::INTERNAL_SERVER_ERROR, "failed to store file");
        }
    }
    info!("stored {file} ({:.3} MiB)", body.len() as f64 / 1_048_576.0);
    state.metrics().upload_accepted(file.kind);
    // Research files cannot settle events or change the station cache.
    if file.kind == FileKind::Storms {
        return StatusCode::CREATED.into_response();
    }
    state.file_added();
    state.new_data();
    // New data may settle events; a pass already running will see it next time.
    if let Err(rejected) = state.start_etl() {
        info!("not starting processing after upload: {rejected:?}");
    }
    StatusCode::CREATED.into_response()
}

/// Writes `body` to a temporary file beside `target`, syncs it, and links
/// it into place. Fails with `AlreadyExists` instead of replacing a file.
async fn publish(directory: &FsPath, target: &FsPath, body: &[u8]) -> io::Result<()> {
    fs::create_dir_all(directory).await?;
    if fs::try_exists(target).await? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let temporary = directory.join(format!(".upload-{}.tmp", Uuid::now_v7()));
    let result = async {
        let mut file = fs::File::create_new(&temporary).await?;
        file.write_all(body).await?;
        file.sync_all().await?;
        // `hard_link` fails if the target exists, so a concurrent upload of
        // the same name cannot replace a published file.
        fs::hard_link(&temporary, target).await
    }
    .await;
    let _ = fs::remove_file(&temporary).await;
    result?;
    let target_dir = target.to_path_buf();
    tokio::task::spawn_blocking(move || noaa_oracle_core::fs::sync_parent_dir(&target_dir))
        .await
        .map_err(io::Error::other)?
}

fn reject(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppParts, Background, Database, FileData, WeatherData,
        auth::{AuthPolicy, Signed},
        file_access::FileAccess,
        oracle::{Oracle, system_clock},
        sources::{NoaaWeather, Sources},
        weather_data::WeatherAccess,
    };
    use axum::body::Bytes;
    use nostr::key::Keys;
    use tokio_util::sync::CancellationToken;

    async fn test_state(
        dir: &tempfile::TempDir,
        weather_dir: std::path::PathBuf,
    ) -> (
        Arc<AppState>,
        Background,
        CancellationToken,
        tokio::task::JoinHandle<anyhow::Result<()>>,
    ) {
        let (database, writer) = Database::open(dir.path()).await.unwrap();
        let shutdown = CancellationToken::new();
        let writer = tokio::spawn(writer.run(shutdown.clone()));
        let file_access: Arc<dyn FileData> =
            Arc::new(FileAccess::new(weather_dir.to_string_lossy().into_owned()));
        let weather =
            WeatherAccess::with_derived_forecasts(file_access.clone(), &dir.path().join("derived"));
        let settlement_weather = Arc::new(weather.settlement_access());
        let weather_db: Arc<dyn WeatherData> = Arc::new(weather);
        let sources = Sources::new(Arc::new(NoaaWeather::new(settlement_weather)), []);
        let oracle = Oracle::new(
            database.clone(),
            sources,
            &dir.path().join("oracle.pem"),
            system_clock(),
        )
        .await
        .unwrap();
        let background = Background::new();
        let state = Arc::new(AppState::new(AppParts {
            remote_url: "https://oracle.example.com".into(),
            weather_dir,
            auth: AuthPolicy::new("https://oracle.example.com", [], []),
            file_access,
            weather_db,
            oracle: Arc::new(oracle),
            database,
            background: background.clone(),
        }));
        (state, background, shutdown, writer)
    }

    fn signed_body(body: &'static [u8]) -> SignedUploader {
        SignedUploader(Signed {
            pubkey: Keys::generate().public_key(),
            body: Bytes::from_static(body),
        })
    }

    #[tokio::test]
    async fn upload_validates_parquet_magic_length_and_io_errors() {
        let dir = tempfile::tempdir().unwrap();
        let weather_dir = dir.path().join("weather");
        std::fs::create_dir_all(&weather_dir).unwrap();
        let (state, background, shutdown, writer) = test_state(&dir, weather_dir).await;

        let name = "observations_2026-01-21T10:00:00Z.parquet";
        let storms = "storms_2026-01-21T10:00:00Z.parquet";
        let generation = state.data_generation();
        for expected in [StatusCode::CREATED, StatusCode::CONFLICT] {
            assert_eq!(
                upload(
                    State(state.clone()),
                    Path(storms.into()),
                    signed_body(b"PAR1PAR1")
                )
                .await
                .status(),
                expected
            );
        }
        assert_eq!(state.data_generation(), generation);
        // Short 4-byte "PAR1" starts & ends with PAR1 but len < 8 (kills < -> ==, * -> /, || -> &&).
        assert_eq!(
            upload(
                State(state.clone()),
                Path(name.into()),
                signed_body(b"PAR1")
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
        // 8-byte bad prefix or bad suffix individually rejected (kills || -> &&).
        assert_eq!(
            upload(
                State(state.clone()),
                Path(name.into()),
                signed_body(b"XXXXPAR1")
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            upload(
                State(state.clone()),
                Path(name.into()),
                signed_body(b"PAR1XXXX")
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
        // Exact 8-byte "PAR1PAR1" is accepted (kills < -> <= and < -> ==).
        assert_eq!(
            upload(
                State(state.clone()),
                Path(name.into()),
                signed_body(b"PAR1PAR1")
            )
            .await
            .status(),
            StatusCode::CREATED
        );
        // Re-uploading the same file returns 409 Conflict.
        assert_eq!(
            upload(
                State(state.clone()),
                Path(name.into()),
                signed_body(b"PAR1PAR1")
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );

        background.stop().await;
        shutdown.cancel();
        writer.await.unwrap().unwrap();

        // Non-AlreadyExists IO error returns 500 Internal Server Error, not 409 Conflict.
        let dir2 = tempfile::tempdir().unwrap();
        let blocker = dir2.path().join("blocker");
        std::fs::write(&blocker, b"not a dir").unwrap();
        let (state2, background2, shutdown2, writer2) =
            test_state(&dir2, blocker.join("weather")).await;
        assert_eq!(
            upload(State(state2), Path(name.into()), signed_body(b"PAR1PAR1"))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        background2.stop().await;
        shutdown2.cancel();
        writer2.await.unwrap().unwrap();
    }
}
