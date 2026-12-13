//! NIP-98 request authentication.
//!
//! Writers sign a kind 27235 event over the request method, the full URL,
//! and the SHA-256 of the body. A request is accepted only when:
//!
//! - the signed URL equals the oracle's configured public URL plus the
//!   request path and query (the `Host` header is not trusted),
//! - the method matches and the event is at most [`MAX_EVENT_AGE`] old,
//! - the `payload` tag matches the body (required whenever there is one),
//! - the signer is on an allowlist for some role, and
//! - the event id has not been used before within the freshness window.
//!
//! Handlers then check the specific [`Role`] explicitly.

use axum::{
    Json,
    body::Bytes,
    extract::{FromRequest, OriginalUri, Request},
    http::{Method, StatusCode, header::AUTHORIZATION},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use log::warn;
use nostr::{
    event::{Event, Kind},
    key::PublicKey,
    nips::nip98::{HttpData, HttpMethod},
    types::Url,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, str::FromStr, sync::Arc, time::Duration};
use time::OffsetDateTime;

use crate::AppState;

/// Accepted clock skew between the signed event and the server.
pub const MAX_EVENT_AGE: Duration = Duration::from_secs(60);
/// An `Authorization` header larger than this is not a NIP-98 event.
const MAX_HEADER_BYTES: usize = 8 * 1024;
/// Remembered event ids. Only allowlisted signers are recorded, so this
/// bounds honest traffic within the freshness window.
const MAX_REMEMBERED_EVENTS: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Creates events and submits entries.
    Coordinator,
    /// Publishes data files and triggers processing.
    Uploader,
}

/// Who may do what, and where requests are signed for.
pub struct AuthPolicy {
    /// Scheme, host, and optional port, without a trailing slash.
    origin: String,
    coordinators: HashSet<PublicKey>,
    uploaders: HashSet<PublicKey>,
}

impl AuthPolicy {
    pub fn new(
        public_url: &str,
        coordinators: impl IntoIterator<Item = PublicKey>,
        uploaders: impl IntoIterator<Item = PublicKey>,
    ) -> Self {
        Self {
            origin: public_url.trim_end_matches('/').to_owned(),
            coordinators: coordinators.into_iter().collect(),
            uploaders: uploaders.into_iter().collect(),
        }
    }

    fn is_known(&self, pubkey: &PublicKey) -> bool {
        self.coordinators.contains(pubkey) || self.uploaders.contains(pubkey)
    }

    pub fn require(&self, role: Role, pubkey: &PublicKey) -> Result<(), AuthError> {
        let allowed = match role {
            Role::Coordinator => &self.coordinators,
            Role::Uploader => &self.uploaders,
        };
        if allowed.contains(pubkey) {
            Ok(())
        } else {
            Err(AuthError::NotAllowed)
        }
    }
}

/// A verified request from an allowlisted signer, with its body.
#[derive(Debug)]
pub struct Signed {
    pub pubkey: PublicKey,
    pub body: Bytes,
}

/// A verified request whose signer is authorized for [`Role::Coordinator`].
/// Role enforcement runs before reading the request body or claiming replay state.
#[derive(Debug)]
pub struct SignedCoordinator(pub Signed);

/// A verified request whose signer is authorized for [`Role::Uploader`].
/// Role enforcement runs before reading the request body or claiming replay state.
#[derive(Debug)]
pub struct SignedUploader(pub Signed);

impl Signed {
    async fn extract_for(
        request: Request,
        state: &Arc<AppState>,
        required_role: Option<Role>,
    ) -> Result<Self, AuthError> {
        let policy = &state.auth;
        let header = request
            .headers()
            .get(AUTHORIZATION)
            .ok_or(AuthError::Missing)?;
        let event = decode_nip98_event(header.as_bytes())?;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let created_at = i64::try_from(event.created_at.as_secs()).unwrap_or(i64::MAX);
        if now.abs_diff(created_at) > MAX_EVENT_AGE.as_secs() {
            return Err(AuthError::Expired);
        }
        let signed =
            HttpData::try_from(event.tags.clone().to_vec()).map_err(|_| AuthError::Malformed)?;
        let path = request
            .extensions()
            .get::<OriginalUri>()
            .map(|OriginalUri(uri)| uri.clone())
            .unwrap_or_else(|| request.uri().clone());
        let path = path.path_and_query().map_or("/", |path| path.as_str());
        let expected_url =
            Url::from_str(&format!("{}{path}", policy.origin)).map_err(|_| AuthError::Mismatch)?;
        let method = http_method(request.method())?;
        if signed.url != expected_url || signed.method != method {
            return Err(AuthError::Mismatch);
        }
        event.verify().map_err(|_| AuthError::BadSignature)?;
        match required_role {
            Some(role) => policy.require(role, &event.pubkey)?,
            None => {
                if !policy.is_known(&event.pubkey) {
                    return Err(AuthError::NotAllowed);
                }
            }
        }

        let body = Bytes::from_request(request, state)
            .await
            .map_err(|_| AuthError::Body)?;
        let digest: [u8; 32] = Sha256::digest(&body).into();
        let payload_matches = match signed.payload {
            Some(payload) => payload.to_bytes() == digest,
            None => body.is_empty(),
        };
        if !payload_matches {
            return Err(AuthError::PayloadMismatch);
        }
        // Commit proof consumption before exposing the authenticated request.
        // All processes share this uniqueness fence; storage failures fail closed.
        let claimed = state
            .database
            .claim_auth_event(
                event.id.to_hex(),
                created_at.saturating_add(MAX_EVENT_AGE.as_secs() as i64),
                MAX_REMEMBERED_EVENTS as i64,
            )
            .await
            .map_err(|error| {
                if !matches!(error, crate::database::WriteError::Unavailable) {
                    log::warn!("auth replay guard database write failed: {error}");
                }
                AuthError::Busy
            })?;
        if !claimed {
            return Err(AuthError::Replayed);
        }
        crate::request_context::set_user(&event.pubkey);
        Ok(Self {
            pubkey: event.pubkey,
            body,
        })
    }
}

impl FromRequest<Arc<AppState>> for Signed {
    type Rejection = AuthError;

    async fn from_request(request: Request, state: &Arc<AppState>) -> Result<Self, AuthError> {
        Self::extract_for(request, state, None).await
    }
}

impl FromRequest<Arc<AppState>> for SignedCoordinator {
    type Rejection = AuthError;

    async fn from_request(request: Request, state: &Arc<AppState>) -> Result<Self, AuthError> {
        Signed::extract_for(request, state, Some(Role::Coordinator))
            .await
            .map(Self)
    }
}

impl FromRequest<Arc<AppState>> for SignedUploader {
    type Rejection = AuthError;

    async fn from_request(request: Request, state: &Arc<AppState>) -> Result<Self, AuthError> {
        Signed::extract_for(request, state, Some(Role::Uploader))
            .await
            .map(Self)
    }
}

fn http_method(method: &Method) -> Result<HttpMethod, AuthError> {
    HttpMethod::from_str(method.as_str()).map_err(|_| AuthError::Mismatch)
}

/// Decodes a NIP-98 `Authorization` header (`Nostr <base64(event)>`) and
/// checks its kind and empty content.
pub fn decode_nip98_event(header: &[u8]) -> Result<Event, AuthError> {
    if header.len() > MAX_HEADER_BYTES {
        return Err(AuthError::Malformed);
    }
    let encoded = std::str::from_utf8(header)
        .ok()
        .and_then(|value| value.strip_prefix("Nostr "))
        .ok_or(AuthError::Malformed)?;
    let event: Event = BASE64
        .decode(encoded)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or(AuthError::Malformed)?;
    if event.kind != Kind::HttpAuth || !event.content.is_empty() {
        return Err(AuthError::Malformed);
    }
    Ok(event)
}

/// Fuzzing harness for NIP-98 header, method, `HttpData` tag, and signature verification.
pub fn fuzz_nip98_auth(data: &[u8]) {
    if let Ok(event) = decode_nip98_event(data) {
        let _ = HttpData::try_from(event.tags.clone().to_vec());
        let _ = event.verify();
    }
    if data.len() <= MAX_HEADER_BYTES {
        let wrapped = format!("Nostr {}", BASE64.encode(data));
        if let Ok(event) = decode_nip98_event(wrapped.as_bytes()) {
            let _ = HttpData::try_from(event.tags.clone().to_vec());
            let _ = event.verify();
        }
    }
    if let Ok(event) = serde_json::from_slice::<Event>(data) {
        let _ = HttpData::try_from(event.tags.clone().to_vec());
        let _ = event.verify();
    }
    if let Ok(method) = Method::from_bytes(data) {
        let _ = http_method(&method);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("missing Authorization header")]
    Missing,
    #[error("Authorization is not a NIP-98 event")]
    Malformed,
    #[error("signed event is too old or in the future")]
    Expired,
    #[error("signed URL or method does not match the request")]
    Mismatch,
    #[error("invalid signature")]
    BadSignature,
    #[error("signed payload hash does not match the body")]
    PayloadMismatch,
    #[error("signer is not allowed to do this")]
    NotAllowed,
    #[error("signed event was already used")]
    Replayed,
    #[error("too many recent requests; retry shortly")]
    Busy,
    #[error("request body could not be read")]
    Body,
}

impl AuthError {
    fn code(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Malformed => "malformed",
            Self::Expired => "expired",
            Self::Mismatch => "mismatch",
            Self::BadSignature => "bad_signature",
            Self::PayloadMismatch => "payload_mismatch",
            Self::NotAllowed => "not_allowed",
            Self::Replayed => "replayed",
            Self::Busy => "busy",
            Self::Body => "body",
        }
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        warn!("rejected signed request: {self}");
        let status = match self {
            Self::Missing
            | Self::Expired
            | Self::Mismatch
            | Self::BadSignature
            | Self::Replayed => StatusCode::UNAUTHORIZED,
            Self::NotAllowed => StatusCode::FORBIDDEN,
            Self::Malformed | Self::PayloadMismatch | Self::Body => StatusCode::BAD_REQUEST,
            Self::Busy => StatusCode::SERVICE_UNAVAILABLE,
        };
        let body = json!({ "error": { "type": self.code(), "detail": self.to_string() } });
        (status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppParts, Background, Database, FileData, WeatherData,
        file_access::FileAccess,
        oracle::{Oracle, system_clock},
        sources::{NoaaWeather, Sources},
        weather_data::WeatherAccess,
    };
    use axum::body::Body;
    use nostr::{
        event::{EventBuilder, FinalizeEvent, Tag},
        key::Keys,
        types::Timestamp,
    };
    use tokio_util::sync::CancellationToken;

    fn sign_header(
        keys: &Keys,
        kind: Kind,
        content: &str,
        url: &str,
        method: &str,
        created_at: i64,
        padding: Option<String>,
    ) -> String {
        let mut tags = vec![Tag::custom("u", [url]), Tag::custom("method", [method])];
        if let Some(pad) = padding {
            tags.push(Tag::custom("pad", [pad]));
        }
        let event = EventBuilder::new(kind, content)
            .tags(tags)
            .custom_created_at(Timestamp::from_secs(u64::try_from(created_at).unwrap()))
            .finalize(keys)
            .unwrap();
        format!(
            "Nostr {}",
            BASE64.encode(serde_json::to_vec(&event).unwrap())
        )
    }

    #[test]
    fn auth_policy_is_known_decode_limits_and_error_codes() {
        let coord = Keys::generate();
        let uploader = Keys::generate();
        let stranger = Keys::generate();
        let policy = AuthPolicy::new(
            "https://oracle.example.com",
            [coord.public_key()],
            [uploader.public_key()],
        );
        assert!(policy.is_known(&coord.public_key()));
        assert!(policy.is_known(&uploader.public_key()));
        assert!(!policy.is_known(&stranger.public_key()));

        let now = OffsetDateTime::now_utc().unix_timestamp();
        // Valid NIP-98 header between (8 + 1024) and (8 * 1024) bytes succeeds.
        let medium = sign_header(
            &coord,
            Kind::HttpAuth,
            "",
            "https://oracle.example.com/test",
            "GET",
            now,
            Some("a".repeat(1500)),
        );
        assert!(medium.len() > 8 + 1024 && medium.len() <= MAX_HEADER_BYTES);
        assert!(decode_nip98_event(medium.as_bytes()).is_ok());

        // Oversized valid NIP-98 header (> MAX_HEADER_BYTES) is rejected.
        let oversized = sign_header(
            &coord,
            Kind::HttpAuth,
            "",
            "https://oracle.example.com/test",
            "GET",
            now,
            Some("a".repeat(7000)),
        );
        assert!(oversized.len() > MAX_HEADER_BYTES);
        assert!(matches!(
            decode_nip98_event(oversized.as_bytes()),
            Err(AuthError::Malformed)
        ));

        // Non-empty content on Kind::HttpAuth and wrong kind with empty content both fail.
        let with_content = sign_header(
            &coord,
            Kind::HttpAuth,
            "not empty",
            "https://oracle.example.com/test",
            "GET",
            now,
            None,
        );
        assert!(matches!(
            decode_nip98_event(with_content.as_bytes()),
            Err(AuthError::Malformed)
        ));
        let wrong_kind = sign_header(
            &coord,
            Kind::TextNote,
            "",
            "https://oracle.example.com/test",
            "GET",
            now,
            None,
        );
        assert!(matches!(
            decode_nip98_event(wrong_kind.as_bytes()),
            Err(AuthError::Malformed)
        ));

        // AuthError::code returns stable machine codes.
        assert_eq!(AuthError::Missing.code(), "missing");
        assert_eq!(AuthError::Malformed.code(), "malformed");
        assert_eq!(AuthError::Expired.code(), "expired");
        assert_eq!(AuthError::Mismatch.code(), "mismatch");
        assert_eq!(AuthError::BadSignature.code(), "bad_signature");
        assert_eq!(AuthError::PayloadMismatch.code(), "payload_mismatch");
        assert_eq!(AuthError::NotAllowed.code(), "not_allowed");
        assert_eq!(AuthError::Replayed.code(), "replayed");
        assert_eq!(AuthError::Busy.code(), "busy");
        assert_eq!(AuthError::Body.code(), "body");
    }

    #[tokio::test]
    async fn signed_extractor_enforces_is_known_and_exact_age_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let weather_dir = dir.path().join("weather");
        std::fs::create_dir_all(&weather_dir).unwrap();
        let (database, writer) = Database::open(dir.path()).await.unwrap();
        let shutdown = CancellationToken::new();
        let writer = tokio::spawn(writer.run(shutdown.clone()));
        let file_access: Arc<dyn FileData> =
            Arc::new(FileAccess::new(weather_dir.to_string_lossy().into_owned()));
        let weather = WeatherAccess::with_derived_forecasts(
            file_access.clone(),
            &weather_dir.join("derived"),
        );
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

        let coord = Keys::generate();
        let stranger = Keys::generate();
        let state = Arc::new(AppState::new(AppParts {
            remote_url: "https://oracle.example.com".into(),
            weather_dir,
            auth: AuthPolicy::new("https://oracle.example.com", [coord.public_key()], []),
            file_access,
            weather_db,
            oracle: Arc::new(oracle),
            database,
            background: Background::new(),
        }));

        // Exact MAX_EVENT_AGE boundary is accepted for a known signer (kills > -> >= and delete !).
        let mut verified_boundary = false;
        for _ in 0..5 {
            let before = OffsetDateTime::now_utc().unix_timestamp();
            let header = sign_header(
                &coord,
                Kind::HttpAuth,
                "",
                "https://oracle.example.com/oracle/test",
                "GET",
                before - MAX_EVENT_AGE.as_secs() as i64,
                None,
            );
            let request = Request::builder()
                .method(Method::GET)
                .uri("/oracle/test")
                .header(AUTHORIZATION, header)
                .body(Body::empty())
                .unwrap();
            let result = Signed::from_request(request, &state).await;
            let after = OffsetDateTime::now_utc().unix_timestamp();
            if before == after {
                let signed = result.expect("exact MAX_EVENT_AGE boundary must be accepted");
                assert_eq!(signed.pubkey, coord.public_key());
                verified_boundary = true;
                break;
            }
        }
        assert!(verified_boundary);

        // Unknown signer is rejected by Signed (required_role: None).
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let header = sign_header(
            &stranger,
            Kind::HttpAuth,
            "",
            "https://oracle.example.com/oracle/test",
            "GET",
            now,
            None,
        );
        let request = Request::builder()
            .method(Method::GET)
            .uri("/oracle/test")
            .header(AUTHORIZATION, header)
            .body(Body::empty())
            .unwrap();
        assert!(matches!(
            Signed::from_request(request, &state).await,
            Err(AuthError::NotAllowed)
        ));

        shutdown.cancel();
        writer.await.unwrap().unwrap();
    }
}
