use crate::{
    AppError, AppState,
    file_access::{FileParams, MAX_LIST_DAYS},
    routes::Audience,
};
use time::{Duration, OffsetDateTime};

/// Range listed when a request gives no bounds.
const DEFAULT_LIST_WINDOW: Duration = Duration::days(7);
/// Longest public date range accepted by `GET /files` (bounds S3/dir fan-out).
const PUBLIC_MAX_LIST_DAYS: usize = 31;
use axum::{
    Json,
    extract::{Query, State},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utoipa::ToSchema;

#[derive(Serialize, Deserialize, ToSchema)]
pub struct Files {
    pub file_names: Vec<String>,
}

#[utoipa::path(
    get,
    path = "/files",
    params(
         FileParams
    ),
    responses(
        (status = OK, description = "Successfully retrieved file names", body = Files),
        (status = BAD_REQUEST, description = "Invalid file params"),
        (status = INTERNAL_SERVER_ERROR, description = "Failed to retrieve file names")
    ))]
pub async fn files(
    audience: Audience,
    State(state): State<Arc<AppState>>,
    Query(mut params): Query<FileParams>,
) -> Result<Json<Files>, AppError> {
    let now = OffsetDateTime::now_utc();
    let end = params.end.unwrap_or(now);
    let start = params.start.unwrap_or(end - DEFAULT_LIST_WINDOW);
    let max_days = match audience {
        Audience::Public => PUBLIC_MAX_LIST_DAYS,
        Audience::Operator => MAX_LIST_DAYS,
    };
    if end < start || end - start > Duration::days(max_days as i64) {
        return Err(AppError::InvalidRequest(format!(
            "start and end must be ordered and at most {max_days} days apart"
        )));
    }
    (params.start, params.end) = (Some(start), Some(end));
    let file_names = state.file_access.grab_file_names(params).await?;
    Ok(Json(Files { file_names }))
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
    use time::macros::datetime;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn files_validates_default_start_ordering_and_exact_max_days_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let weather_dir = dir.path().join("weather");
        std::fs::create_dir_all(&weather_dir).unwrap();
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

        let anchor = datetime!(2026-02-01 12:00 UTC);
        // Default start = end - 7 days (kills - -> +).
        let default_start = FileParams {
            start: None,
            end: Some(anchor),
            observations: None,
            forecasts: None,
            storms: None,
        };
        assert!(
            files(Audience::Public, State(state.clone()), Query(default_start))
                .await
                .is_ok()
        );

        // start == end is valid (kills < -> <= and < -> ==).
        let equal = FileParams {
            start: Some(anchor),
            end: Some(anchor),
            observations: None,
            forecasts: None,
            storms: None,
        };
        assert!(
            files(Audience::Public, State(state.clone()), Query(equal))
                .await
                .is_ok()
        );

        // start < end is valid (kills < -> >).
        let ordered = FileParams {
            start: Some(anchor - Duration::days(1)),
            end: Some(anchor),
            observations: None,
            forecasts: None,
            storms: None,
        };
        assert!(
            files(Audience::Public, State(state.clone()), Query(ordered))
                .await
                .is_ok()
        );

        // end < start is rejected.
        let reversed = FileParams {
            start: Some(anchor),
            end: Some(anchor - Duration::days(1)),
            observations: None,
            forecasts: None,
            storms: None,
        };
        assert!(
            files(Audience::Public, State(state.clone()), Query(reversed))
                .await
                .is_err()
        );

        // Exact PUBLIC_MAX_LIST_DAYS span is accepted (kills > -> >=); +1 day is rejected.
        let exact_max = FileParams {
            start: Some(anchor - Duration::days(PUBLIC_MAX_LIST_DAYS as i64)),
            end: Some(anchor),
            observations: None,
            forecasts: None,
            storms: None,
        };
        assert!(
            files(Audience::Public, State(state.clone()), Query(exact_max))
                .await
                .is_ok()
        );
        let over_max = FileParams {
            start: Some(anchor - Duration::days(PUBLIC_MAX_LIST_DAYS as i64 + 1)),
            end: Some(anchor),
            observations: None,
            forecasts: None,
            storms: None,
        };
        assert!(
            files(Audience::Public, State(state), Query(over_max))
                .await
                .is_err()
        );

        shutdown.cancel();
        writer.await.unwrap().unwrap();
    }
}
