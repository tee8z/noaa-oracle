use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, header},
};
use std::sync::Arc;

use crate::{AppError, AppState, file_access::ParquetFileName};

#[utoipa::path(
    get,
    path = "/file/{filename}",
    params(
         ("filename" = String, Path, description = "Name of file to download"),
    ),
    responses(
        (status = OK, description = "Successfully retrieved file", content_type = "application/parquet", body = Vec<u8>),
        (status = BAD_REQUEST, description = "Invalid file name"),
        (status = NOT_FOUND, description = "File not found"),
    ))]
pub async fn download(
    State(state): State<Arc<AppState>>,
    Path(filename): Path<String>,
) -> Result<(HeaderMap, Body), AppError> {
    let file = ParquetFileName::parse(&filename)?;
    let body = state.file_access.download_file(&file).await?;

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/parquet"),
    );
    // The validated name contains only ASCII, so the header value is valid.
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{file}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    Ok((headers, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppParts, Background, Database, FileData, WeatherData,
        auth::AuthPolicy,
        file_access::FileAccess,
        oracle::{Oracle, system_clock},
        sources::{NoaaWeather, Sources},
        weather_data::WeatherAccess,
    };
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn download_streams_parquet_with_expected_headers_and_rejects_bad_names() {
        let dir = tempfile::tempdir().unwrap();
        let weather_dir = dir.path().join("weather");
        let day_dir = weather_dir.join("2026-01-21");
        std::fs::create_dir_all(&day_dir).unwrap();
        let filename = "observations_2026-01-21T10:00:00Z.parquet";
        std::fs::write(day_dir.join(filename), b"PAR1helloPAR1").unwrap();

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
        let state = Arc::new(AppState::new(AppParts {
            remote_url: "https://oracle.example.com".into(),
            weather_dir,
            auth: AuthPolicy::new("https://oracle.example.com", [], []),
            file_access,
            weather_db,
            oracle: Arc::new(oracle),
            database,
            background: Background::new(),
        }));

        let (headers, body) = download(State(state.clone()), Path(filename.to_owned()))
            .await
            .unwrap();
        assert_eq!(
            headers.get(header::CONTENT_TYPE).unwrap(),
            "application/parquet"
        );
        assert_eq!(
            headers.get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"observations_2026-01-21T10:00:00Z.parquet\""
        );
        let bytes = axum::body::to_bytes(body, 1024).await.unwrap();
        assert_eq!(bytes.as_ref(), b"PAR1helloPAR1");

        assert!(
            download(State(state), Path("../bad.parquet".into()))
                .await
                .is_err()
        );

        shutdown.cancel();
        writer.await.unwrap().unwrap();
    }
}
