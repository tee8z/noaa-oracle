//! Configuration, logging, and bounded HTTP fetching for NOAA sources.

use async_compression::tokio::bufread::GzipDecoder;
use clap::Parser;
use futures::{StreamExt, TryStreamExt};
use noaa_oracle_core::{
    ConfigSource, DEFAULT_FETCH_INTERVAL, DEFAULT_ORACLE_PORT, DEFAULT_USER_AGENT,
    find_config_file, load_config,
};
use reqwest::{Client, StatusCode, Url};
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_retry::{RetryTransientMiddleware, policies::ExponentialBackoff};
use slog::{Drain, Level, Logger, debug, o};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, sync::Mutex};
use tokio_util::compat::FuturesAsyncReadCompatExt;

/// Largest response body accepted from NOAA, compressed or not.
pub const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;
/// Largest per-batch forecast XML document (matches oracle verification cap).
pub const MAX_FORECAST_XML_BYTES: u64 = 16 * 1024 * 1024;
/// Largest decompressed gzip body; a larger one is treated as hostile.
pub const MAX_DECOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum HTTP redirects followed for NOAA upstream fetches.
const MAX_REDIRECTS: usize = 3;
/// Hostnames allowed for NOAA upstream requests and redirect targets.
const ALLOWED_NOAA_HOSTS: &[&str] = &[
    "aviationweather.gov",
    "api.weather.gov",
    "graphical.weather.gov",
    "digital.weather.gov",
    "www.weather.gov",
    "noaa-mrms-pds.s3.amazonaws.com",
    "data.rcc-acis.org",
];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Parser, Clone, Debug, serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
#[command(
    author,
    version,
    about = "NOAA Daemon - Fetches weather data and uploads to oracle"
)]
pub struct Cli {
    /// Path to config file (TOML format)
    /// Searched in order: this flag, $NOAA_DAEMON_CONFIG, ./daemon.toml,
    /// $XDG_CONFIG_HOME/noaa-oracle/daemon.toml, /etc/noaa-oracle/daemon.toml
    #[arg(short, long)]
    #[serde(skip)]
    pub config: Option<PathBuf>,

    /// Log level: trace, debug, info, warn, error
    #[arg(short, long, env = "NOAA_DAEMON_LEVEL")]
    pub level: Option<String>,

    /// Oracle public URL (scheme://host[:port]); must match the oracle's
    /// `remote_url`, because uploads are signed over it
    #[arg(short, long, env = "NOAA_DAEMON_BASE_URL")]
    pub base_url: Option<String>,

    /// Local directory for parquet files before and after upload
    #[arg(short, long, env = "NOAA_DAEMON_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Fetch interval in seconds (NOAA updates hourly)
    #[arg(short, long, env = "NOAA_DAEMON_SLEEP_INTERVAL")]
    pub sleep_interval: Option<u64>,

    /// Seconds for the rate limiter to refill `token_capacity` requests
    #[arg(short, long, env = "NOAA_DAEMON_REFILL_RATE")]
    pub refill_rate: Option<f64>,

    /// Requests allowed per `refill_rate` seconds
    #[arg(short, long, env = "NOAA_DAEMON_TOKEN_CAPACITY")]
    pub token_capacity: Option<usize>,

    /// HTTP User-Agent header for NOAA API requests
    #[arg(short, long, env = "NOAA_DAEMON_USER_AGENT")]
    pub user_agent: Option<String>,

    /// Path to the daemon's upload signing key (secp256k1 PEM, mode 0600;
    /// created if missing). Its npub goes in the oracle's uploader_pubkeys.
    #[arg(long, env = "NOAA_DAEMON_PRIVATE_KEY")]
    pub private_key: Option<PathBuf>,

    /// Fraction of stations that must have forecasts before a run publishes
    #[arg(long, env = "NOAA_DAEMON_MIN_FORECAST_COVERAGE")]
    pub min_forecast_coverage: Option<f64>,

    /// Hours of METAR history fetched per run (1..24; must exceed fetch interval)
    #[arg(long, env = "NOAA_DAEMON_OBSERVATION_HISTORY_HOURS")]
    pub observation_history_hours: Option<u32>,

    /// Stations in each history API request (1..25)
    #[arg(long, env = "NOAA_DAEMON_OBSERVATION_BATCH_SIZE")]
    pub observation_batch_size: Option<usize>,

    /// Collect and publish this many past hours once (1..96), then exit.
    /// Run separately from the scheduled collector to share NOAA's rate budget.
    #[arg(long)]
    #[serde(skip)]
    pub backfill_hours: Option<u32>,

    /// Days to keep published parquet files locally
    #[arg(long, env = "NOAA_DAEMON_RETENTION_DAYS")]
    pub retention_days: Option<u64>,

    /// S3 bucket for parquet archival
    #[arg(long, env = "NOAA_DAEMON_S3_BUCKET")]
    pub s3_bucket: Option<String>,

    /// S3 endpoint URL (for moto/localstack, leave unset for AWS)
    #[arg(long, env = "NOAA_DAEMON_S3_ENDPOINT")]
    pub s3_endpoint: Option<String>,
}

/// Validated settings.
#[derive(Clone, Debug)]
pub struct Configuration {
    pub level: Level,
    pub base_url: Url,
    pub data_dir: PathBuf,
    pub interval: Duration,
    pub refill_period: Duration,
    pub token_capacity: usize,
    pub user_agent: String,
    pub private_key: PathBuf,
    pub min_forecast_coverage: f64,
    pub observation_history: crate::HistoryConfig,
    pub retention: Duration,
    pub s3: Option<S3Settings>,
}

#[derive(Clone, Debug)]
pub struct S3Settings {
    pub bucket: String,
    pub endpoint: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}")]
    File {
        path: PathBuf,
        #[source]
        source: anyhow::Error,
    },
    #[error("invalid base_url {0:?}: expected http(s)://host[:port] without a path")]
    BaseUrl(String),
    #[error("invalid log level {0:?}")]
    Level(String),
    #[error("{0} must be positive")]
    NotPositive(&'static str),
    #[error("min_forecast_coverage must be between 0 and 1")]
    Coverage,
    #[error("invalid observation history configuration: {0}")]
    ObservationHistory(String),
}

impl Cli {
    /// Parses flags and merges them over the config file; flags and
    /// environment variables win. A config file that exists but does not
    /// parse is an error, never silently ignored.
    pub fn load() -> Result<Self, ConfigError> {
        let cli = Cli::parse();
        let source = match &cli.config {
            Some(path) => ConfigSource::Explicit(path.clone()),
            None => find_config_file("NOAA_DAEMON_CONFIG", "daemon.toml"),
        };
        let file: Cli = match source.path() {
            Some(path) => load_config(&source).map_err(|source| ConfigError::File {
                path: path.clone(),
                source,
            })?,
            None => Cli::default(),
        };
        Ok(Cli {
            config: cli.config,
            level: cli.level.or(file.level),
            base_url: cli.base_url.or(file.base_url),
            data_dir: cli.data_dir.or(file.data_dir),
            sleep_interval: cli.sleep_interval.or(file.sleep_interval),
            refill_rate: cli.refill_rate.or(file.refill_rate),
            token_capacity: cli.token_capacity.or(file.token_capacity),
            user_agent: cli.user_agent.or(file.user_agent),
            private_key: cli.private_key.or(file.private_key),
            min_forecast_coverage: cli.min_forecast_coverage.or(file.min_forecast_coverage),
            observation_history_hours: cli
                .observation_history_hours
                .or(file.observation_history_hours),
            observation_batch_size: cli.observation_batch_size.or(file.observation_batch_size),
            backfill_hours: cli.backfill_hours,
            retention_days: cli.retention_days.or(file.retention_days),
            s3_bucket: cli.s3_bucket.or(file.s3_bucket),
            s3_endpoint: cli.s3_endpoint.or(file.s3_endpoint),
        })
    }

    pub fn configuration(&self) -> Result<Configuration, ConfigError> {
        if self
            .backfill_hours
            .is_some_and(|hours| !(1..=96).contains(&hours))
        {
            return Err(ConfigError::ObservationHistory(
                "backfill_hours must be between 1 and 96".into(),
            ));
        }
        let level = match self
            .level
            .as_deref()
            .unwrap_or("info")
            .to_lowercase()
            .as_str()
        {
            "trace" => Level::Trace,
            "debug" => Level::Debug,
            "info" => Level::Info,
            "warn" => Level::Warning,
            "error" => Level::Error,
            other => return Err(ConfigError::Level(other.to_owned())),
        };
        let base_url = self
            .base_url
            .clone()
            .unwrap_or_else(|| format!("http://localhost:{DEFAULT_ORACLE_PORT}"));
        let base_url = validate_origin(&base_url)?;
        let positive_seconds = |value: f64, name| {
            if value.is_finite() && value > 0.0 {
                Ok(Duration::from_secs_f64(value))
            } else {
                Err(ConfigError::NotPositive(name))
            }
        };
        let token_capacity = self.token_capacity.unwrap_or(3);
        if token_capacity == 0 {
            return Err(ConfigError::NotPositive("token_capacity"));
        }
        let min_forecast_coverage = self.min_forecast_coverage.unwrap_or(0.8);
        if !(0.0..=1.0).contains(&min_forecast_coverage) {
            return Err(ConfigError::Coverage);
        }
        let observation_history = crate::HistoryConfig {
            hours: self.observation_history_hours.unwrap_or(4),
            batch_size: self.observation_batch_size.unwrap_or(25),
        };
        observation_history
            .validate()
            .map_err(|e| ConfigError::ObservationHistory(e.to_string()))?;
        if self.sleep_interval.unwrap_or(DEFAULT_FETCH_INTERVAL)
            >= u64::from(observation_history.hours) * 3600
        {
            return Err(ConfigError::ObservationHistory(
                "history window must exceed fetch interval".into(),
            ));
        }
        let retention_days = self.retention_days.unwrap_or(7);
        if retention_days == 0 {
            return Err(ConfigError::NotPositive("retention_days"));
        }
        Ok(Configuration {
            level,
            base_url,
            data_dir: self
                .data_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("./data")),
            interval: positive_seconds(
                self.sleep_interval.unwrap_or(DEFAULT_FETCH_INTERVAL) as f64,
                "sleep_interval",
            )?,
            refill_period: positive_seconds(self.refill_rate.unwrap_or(15.0), "refill_rate")?,
            token_capacity,
            user_agent: self
                .user_agent
                .clone()
                .unwrap_or_else(|| DEFAULT_USER_AGENT.to_owned()),
            private_key: self
                .private_key
                .clone()
                .unwrap_or_else(|| PathBuf::from("./daemon_private_key.pem")),
            min_forecast_coverage,
            observation_history,
            retention: Duration::from_secs(retention_days * 24 * 60 * 60),
            s3: self
                .s3_bucket
                .clone()
                .filter(|bucket| !bucket.is_empty())
                .map(|bucket| S3Settings {
                    bucket,
                    endpoint: self
                        .s3_endpoint
                        .clone()
                        .filter(|endpoint| !endpoint.is_empty()),
                }),
        })
    }
}

/// Accepts `http(s)://host[:port]` without credentials, path, or query.
fn validate_origin(url: &str) -> Result<Url, ConfigError> {
    let invalid = || ConfigError::BaseUrl(url.to_owned());
    let parsed = Url::parse(url.trim_end_matches('/')).map_err(|_| invalid())?;
    let origin_only = matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some()
        && parsed.path() == "/"
        && parsed.query().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none();
    if origin_only {
        Ok(parsed)
    } else {
        Err(invalid())
    }
}

pub fn setup_logger(level: Level) -> Logger {
    let decorator = slog_term::TermDecorator::new().build();
    let drain = slog_term::CompactFormat::new(decorator).build().fuse();
    let drain = slog_async::Async::new(drain).build().fuse();
    let drain = drain.filter_level(level).fuse();
    slog::Logger::root(drain, o!("version" => env!("CARGO_PKG_VERSION")))
}

/// Token bucket: `capacity` requests per `period`, refilled continuously.
pub struct RateLimiter {
    capacity: f64,
    tokens: f64,
    per_second: f64,
    last_refill: Instant,
}

impl RateLimiter {
    pub fn new(capacity: usize, period: Duration) -> Self {
        let capacity = capacity as f64;
        RateLimiter {
            capacity,
            tokens: capacity,
            per_second: capacity / period.as_secs_f64(),
            last_refill: Instant::now(),
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.per_second).min(self.capacity);
        self.last_refill = now;
    }

    /// Takes a token, or returns how long until one is available.
    fn try_take(&mut self, now: Instant) -> Result<(), Duration> {
        self.refill(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64(
                (1.0 - self.tokens) / self.per_second,
            ))
        }
    }

    /// Waits for a token. The lock is held only for the accounting, never
    /// across the wait or the request.
    pub async fn acquire(limiter: &Mutex<RateLimiter>) {
        loop {
            let wait = match limiter.lock().await.try_take(Instant::now()) {
                Ok(()) => return,
                Err(wait) => wait,
            };
            tokio::time::sleep(wait).await;
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("request to {url} failed")]
    Request {
        url: String,
        #[source]
        source: reqwest_middleware::Error,
    },
    #[error("reading the response from {url} failed")]
    Body {
        url: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{url} answered {status}")]
    Status { url: String, status: StatusCode },
    #[error("{url} returned more than {limit} bytes")]
    TooLarge { url: String, limit: u64 },
    #[error("{url} returned text that is not UTF-8")]
    NotUtf8 { url: String },
    #[error("disallowed upstream URL or redirect target: {url}")]
    DisallowedUrl { url: String },
    #[error("failed to build the HTTP client")]
    Client(#[source] reqwest::Error),
}

fn is_allowed_noaa_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(|host| {
            ALLOWED_NOAA_HOSTS
                .iter()
                .any(|allowed| host.eq_ignore_ascii_case(allowed))
        })
}

fn is_allowed_request_url(url: &Url) -> bool {
    if is_allowed_noaa_url(url) {
        return true;
    }
    #[cfg(test)]
    if url.scheme() == "http"
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    {
        return true;
    }
    false
}

/// Fetches NOAA documents with one shared client, a rate limit, transient
/// retries, status checks, and size limits.
pub struct XmlFetcher {
    logger: Logger,
    client: ClientWithMiddleware,
    history_client: Client,
    rate_limiter: Arc<Mutex<RateLimiter>>,
    /// AWC is a separate API from the forecast source. Keep every METAR request
    /// below its 100 requests/minute limit without spending forecast tokens.
    history_rate_limiter: Mutex<RateLimiter>,
}

impl XmlFetcher {
    pub fn new(
        logger: Logger,
        user_agent: &str,
        rate_limiter: Arc<Mutex<RateLimiter>>,
    ) -> Result<XmlFetcher, FetchError> {
        let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error("too many redirects");
            }
            if !is_allowed_noaa_url(attempt.url()) {
                return attempt.error("redirect target is not an allowlisted HTTPS NOAA host");
            }
            attempt.follow()
        });
        let client = Client::builder()
            .user_agent(user_agent)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(redirect_policy)
            .build()
            .map_err(FetchError::Client)?;
        let retry_policy = ExponentialBackoff::builder().build_with_max_retries(3);
        Ok(Self {
            logger,
            history_client: client.clone(),
            client: ClientBuilder::new(client)
                .with(RetryTransientMiddleware::new_with_policy(retry_policy))
                .build(),
            rate_limiter,
            history_rate_limiter: Mutex::new(RateLimiter::new(1, Duration::from_secs(1))),
        })
    }

    async fn get(
        &self,
        url: &str,
        timeout: Duration,
        limit: u64,
    ) -> Result<reqwest::Response, FetchError> {
        let parsed = Url::parse(url).map_err(|_| FetchError::DisallowedUrl { url: redact(url) })?;
        if !is_allowed_request_url(&parsed) {
            return Err(FetchError::DisallowedUrl { url: redact(url) });
        }
        RateLimiter::acquire(&self.rate_limiter).await;
        debug!(self.logger, "requesting: {}", redact(url));
        let response = self
            .client
            .get(url)
            .timeout(timeout)
            .send()
            .await
            .map_err(|source| FetchError::Request {
                url: redact(url),
                source,
            })?;
        if !is_allowed_request_url(response.url()) {
            return Err(FetchError::DisallowedUrl {
                url: redact(response.url().as_str()),
            });
        }
        if !response.status().is_success() {
            return Err(FetchError::Status {
                url: redact(url),
                status: response.status(),
            });
        }
        if response
            .content_length()
            .is_some_and(|length| length > limit)
        {
            return Err(FetchError::TooLarge {
                url: redact(url),
                limit,
            });
        }
        Ok(response)
    }

    /// One bounded request preserving the status of the history API. Retrying
    /// middleware is deliberately bypassed: every physical request takes a
    /// rate-limit token, and the history collector records any failure.
    pub async fn fetch_history_xml(&self, url: &str) -> Result<(u16, String), FetchError> {
        RateLimiter::acquire(&self.history_rate_limiter).await;
        self.fetch_bounded_evidence(url, MAX_RESPONSE_BYTES).await
    }

    /// The RR7 collector enforces its separate one-request-per-second NWS limit.
    pub(crate) async fn fetch_shef_json(&self, url: &str) -> Result<(u16, String), FetchError> {
        self.fetch_bounded_evidence(url, 8 * 1024 * 1024).await
    }

    /// Bounded binary GET for NOAA MRMS `.grib2.gz` files on `noaa-mrms-pds.s3.amazonaws.com`.
    pub async fn fetch_mrms_bytes(&self, url: &str) -> Result<(u16, Vec<u8>), FetchError> {
        const MRMS_LIMIT: u64 = 16 * 1024 * 1024;
        let parsed = Url::parse(url).map_err(|_| FetchError::DisallowedUrl { url: redact(url) })?;
        if !is_allowed_request_url(&parsed) {
            return Err(FetchError::DisallowedUrl { url: redact(url) });
        }
        let response = self
            .history_client
            .get(url)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|source| FetchError::Request {
                url: redact(url),
                source: source.into(),
            })?;
        if !is_allowed_request_url(response.url()) {
            return Err(FetchError::DisallowedUrl {
                url: redact(response.url().as_str()),
            });
        }
        let status = response.status();
        if response
            .content_length()
            .is_some_and(|length| length > MRMS_LIMIT)
        {
            return Err(FetchError::TooLarge {
                url: redact(url),
                limit: MRMS_LIMIT,
            });
        }
        let body = read_limited(
            response
                .bytes_stream()
                .map_err(std::io::Error::other)
                .into_async_read()
                .compat(),
            MRMS_LIMIT,
            url,
        )
        .await?;
        Ok((status.as_u16(), body))
    }

    /// Bounded JSON POST for NOAA Regional Climate Center ACIS (`data.rcc-acis.org`).
    pub async fn post_acis_json(
        &self,
        url: &str,
        payload: String,
    ) -> Result<(u16, String), FetchError> {
        const ACIS_LIMIT: u64 = 8 * 1024 * 1024;
        let parsed = Url::parse(url).map_err(|_| FetchError::DisallowedUrl { url: redact(url) })?;
        if !is_allowed_request_url(&parsed) {
            return Err(FetchError::DisallowedUrl { url: redact(url) });
        }
        let response = self
            .history_client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|source| FetchError::Request {
                url: redact(url),
                source: source.into(),
            })?;
        if !is_allowed_request_url(response.url()) {
            return Err(FetchError::DisallowedUrl {
                url: redact(response.url().as_str()),
            });
        }
        let status = response.status();
        if response
            .content_length()
            .is_some_and(|length| length > ACIS_LIMIT)
        {
            return Err(FetchError::TooLarge {
                url: redact(url),
                limit: ACIS_LIMIT,
            });
        }
        let body = read_limited(
            response
                .bytes_stream()
                .map_err(std::io::Error::other)
                .into_async_read()
                .compat(),
            ACIS_LIMIT,
            url,
        )
        .await?;
        let body = String::from_utf8(body).map_err(|_| FetchError::NotUtf8 { url: redact(url) })?;
        Ok((status.as_u16(), body))
    }

    async fn fetch_bounded_evidence(
        &self,
        url: &str,
        limit: u64,
    ) -> Result<(u16, String), FetchError> {
        let parsed = Url::parse(url).map_err(|_| FetchError::DisallowedUrl { url: redact(url) })?;
        if !is_allowed_request_url(&parsed) {
            return Err(FetchError::DisallowedUrl { url: redact(url) });
        }
        let response = self
            .history_client
            .get(url)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|source| FetchError::Request {
                url: redact(url),
                source: source.into(),
            })?;
        if !is_allowed_request_url(response.url()) {
            return Err(FetchError::DisallowedUrl {
                url: redact(response.url().as_str()),
            });
        }
        let status = response.status();
        if response
            .content_length()
            .is_some_and(|length| length > limit)
        {
            return Err(FetchError::TooLarge {
                url: redact(url),
                limit,
            });
        }
        let body = read_limited(
            response
                .bytes_stream()
                .map_err(std::io::Error::other)
                .into_async_read()
                .compat(),
            limit,
            url,
        )
        .await?;
        let body = String::from_utf8(body).map_err(|_| FetchError::NotUtf8 { url: redact(url) })?;
        Ok((status.as_u16(), body))
    }

    pub async fn fetch_xml(&self, url: &str) -> Result<String, FetchError> {
        self.fetch_xml_limited(url, MAX_RESPONSE_BYTES).await
    }

    pub async fn fetch_xml_limited(&self, url: &str, limit: u64) -> Result<String, FetchError> {
        let response = self.get(url, REQUEST_TIMEOUT, limit).await?;
        let body = read_limited(
            response
                .bytes_stream()
                .map_err(std::io::Error::other)
                .into_async_read()
                .compat(),
            limit,
            url,
        )
        .await?;
        String::from_utf8(body).map_err(|_| FetchError::NotUtf8 { url: redact(url) })
    }

    pub async fn fetch_xml_gzip(&self, url: &str) -> Result<String, FetchError> {
        let response = self.get(url, DOWNLOAD_TIMEOUT, MAX_RESPONSE_BYTES).await?;
        // Count compressed bytes as they are read, then bound the output.
        let mut compressed_seen: u64 = 0;
        let compressed = response
            .bytes_stream()
            .map_err(std::io::Error::other)
            .map(move |chunk| {
                let chunk = chunk?;
                compressed_seen += chunk.len() as u64;
                if compressed_seen > MAX_RESPONSE_BYTES {
                    return Err(std::io::Error::other("compressed body too large"));
                }
                Ok(chunk)
            })
            .into_async_read()
            .compat();
        let decoder = GzipDecoder::new(tokio::io::BufReader::new(compressed));
        let body = read_limited(decoder, MAX_DECOMPRESSED_BYTES, url).await?;
        String::from_utf8(body).map_err(|_| FetchError::NotUtf8 { url: redact(url) })
    }
}

/// Reads at most `limit` bytes; more is an error rather than truncation.
async fn read_limited(
    reader: impl tokio::io::AsyncRead + Unpin,
    limit: u64,
    url: &str,
) -> Result<Vec<u8>, FetchError> {
    let mut body = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut body)
        .await
        .map_err(|source| FetchError::Body {
            url: redact(url),
            source,
        })?;
    if body.len() as u64 > limit {
        return Err(FetchError::TooLarge {
            url: redact(url),
            limit,
        });
    }
    Ok(body)
}

/// Decompresses a gzip payload into UTF-8 text, rejecting payloads that expand
/// beyond `limit` bytes. Exposed for bounded decompression tests and fuzzing.
pub fn decompress_gzip_limited(compressed: &[u8], limit: u64) -> Result<String, FetchError> {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    let rt = RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread tokio runtime")
    });
    rt.block_on(async {
        let decoder = GzipDecoder::new(tokio::io::BufReader::new(compressed));
        let body = read_limited(decoder, limit, "https://example.invalid/gzip").await?;
        String::from_utf8(body).map_err(|_| FetchError::NotUtf8 {
            url: redact("https://example.invalid/gzip"),
        })
    })
}

/// The URL without credentials or query, for logs and errors.
pub fn redact(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.to_string()
        }
        Err(_) => String::from("<invalid url>"),
    }
}

/// Parses NOAA XML. Same-named siblings are not always adjacent in NOAA
/// documents (precipitation types interleave with wind elements), so
/// overlapping sequences are enabled.
pub fn parse_xml<'de, T: serde::Deserialize<'de>>(xml: &str) -> Result<T, serde_xml_rs::Error> {
    serde_xml_rs::SerdeXml::new()
        .overlapping_sequences(true)
        .from_str(xml)
}

#[cfg(test)]
mod tests {
    /// Clap checks its definition (duplicate short flags and the like) only
    /// when the binary starts, so check it here.
    #[test]
    fn the_command_line_definition_is_consistent() {
        use clap::CommandFactory;
        super::Cli::command().debug_assert();
    }

    use super::*;
    use async_compression::tokio::write::GzipEncoder;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn the_rate_limiter_caps_tokens_and_refills_over_the_period() {
        let start = Instant::now();
        let mut limiter = RateLimiter::new(3, Duration::from_secs(15));
        limiter.last_refill = start;
        for _ in 0..3 {
            assert!(limiter.try_take(start).is_ok());
        }
        let wait = limiter.try_take(start).unwrap_err();
        assert_eq!(wait, Duration::from_secs(5), "one token per 5 s");
        // A long idle period never banks more than the capacity.
        let later = start + Duration::from_secs(3600);
        for _ in 0..3 {
            assert!(limiter.try_take(later).is_ok());
        }
        assert!(limiter.try_take(later).is_err());
    }

    #[tokio::test]
    async fn observation_requests_do_not_wait_for_forecast_tokens() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/metar", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });
        let forecast = Arc::new(Mutex::new(RateLimiter::new(1, Duration::from_secs(3600))));
        RateLimiter::acquire(&forecast).await;
        let fetcher =
            XmlFetcher::new(Logger::root(slog::Discard, o!()), "test", forecast.clone()).unwrap();
        let response =
            tokio::time::timeout(Duration::from_secs(2), fetcher.fetch_history_xml(&url))
                .await
                .expect("observation API must not wait an hour for a forecast token")
                .unwrap();
        assert_eq!(response, (200, "ok".into()));
        assert!(forecast.lock().await.try_take(Instant::now()).is_err());
        let history = fetcher.history_rate_limiter.lock().await;
        assert_eq!(history.capacity, 1.0);
        assert_eq!(
            history.per_second, 1.0,
            "at most 60 METAR requests/minute after the initial token"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn oversized_and_gzip_bomb_bodies_are_rejected() {
        let small = read_limited(&b"12345"[..], 5, "https://x.test/a").await;
        assert_eq!(small.unwrap(), b"12345");
        assert!(matches!(
            read_limited(&b"123456"[..], 5, "https://x.test/a").await,
            Err(FetchError::TooLarge { limit: 5, .. })
        ));
        // 1 MiB of zeros compresses to about 1 KiB.
        let mut encoder = GzipEncoder::new(Vec::new());
        encoder.write_all(&vec![0u8; 1024 * 1024]).await.unwrap();
        encoder.shutdown().await.unwrap();
        let compressed = encoder.into_inner();
        assert!(compressed.len() < 4096);
        let decoder = GzipDecoder::new(tokio::io::BufReader::new(&compressed[..]));
        assert!(matches!(
            read_limited(decoder, 64 * 1024, "https://x.test/a").await,
            Err(FetchError::TooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn cross_host_and_non_https_redirects_are_refused() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/redirect", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        });
        let limiter = Arc::new(Mutex::new(RateLimiter::new(5, Duration::from_secs(1))));
        let fetcher = XmlFetcher::new(Logger::root(slog::Discard, o!()), "test", limiter).unwrap();
        assert!(fetcher.fetch_history_xml(&url).await.is_err());
        assert!(matches!(
            fetcher
                .fetch_history_xml("http://169.254.169.254/latest/meta-data/")
                .await,
            Err(FetchError::DisallowedUrl { .. })
        ));
        server.await.unwrap();
    }

    #[test]
    fn observation_history_configuration_requires_bounded_overlap() {
        for change in [
            |cli: &mut Cli| cli.observation_history_hours = Some(0),
            |cli: &mut Cli| cli.observation_history_hours = Some(25),
            |cli: &mut Cli| cli.observation_batch_size = Some(0),
            |cli: &mut Cli| cli.observation_batch_size = Some(26),
            |cli: &mut Cli| cli.sleep_interval = Some(4 * 3600),
        ] {
            let mut cli = Cli::default();
            change(&mut cli);
            assert!(matches!(
                cli.configuration(),
                Err(ConfigError::ObservationHistory(_))
            ));
        }
        let config: Cli =
            toml::from_str("observation_history_hours = 4\nobservation_batch_size = 10").unwrap();
        let validated = config.configuration().unwrap();
        assert_eq!(validated.observation_history.hours, 4);
        assert_eq!(validated.observation_history.batch_size, 10);
        assert_eq!(
            Cli::default()
                .configuration()
                .unwrap()
                .observation_history
                .hours,
            4
        );
    }

    #[test]
    fn backfill_is_explicit_bounded_and_does_not_change_regular_collection() {
        for hours in [0, 97, u32::MAX] {
            let cli = Cli {
                backfill_hours: Some(hours),
                ..Cli::default()
            };
            assert!(cli.configuration().is_err());
        }
        let cli = Cli::try_parse_from(["daemon", "--backfill-hours", "96"]).unwrap();
        assert_eq!(cli.backfill_hours, Some(96));
        assert_eq!(cli.configuration().unwrap().observation_history.hours, 4);
        assert_eq!(Cli::default().backfill_hours, None);
        assert!(toml::from_str::<Cli>("backfill_hours = 96").is_err());
    }

    #[test]
    fn invalid_configuration_is_rejected() {
        let with = |change: fn(&mut Cli)| {
            let mut cli = Cli::default();
            change(&mut cli);
            cli.configuration()
        };
        assert!(with(|_| {}).is_ok());
        assert!(matches!(
            with(|cli| cli.sleep_interval = Some(0)),
            Err(ConfigError::NotPositive("sleep_interval"))
        ));
        assert!(matches!(
            with(|cli| cli.token_capacity = Some(0)),
            Err(ConfigError::NotPositive("token_capacity"))
        ));
        assert!(matches!(
            with(|cli| cli.refill_rate = Some(0.0)),
            Err(ConfigError::NotPositive("refill_rate"))
        ));
        assert!(matches!(
            with(|cli| cli.min_forecast_coverage = Some(1.5)),
            Err(ConfigError::Coverage)
        ));
        assert!(matches!(
            with(|cli| cli.base_url = Some("http://u:p@oracle.test".into())),
            Err(ConfigError::BaseUrl(_))
        ));
        assert!(matches!(
            with(|cli| cli.level = Some("loud".into())),
            Err(ConfigError::Level(_))
        ));
        assert!(toml::from_str::<Cli>("base_urll = \"x\"").is_err());
    }

    #[test]
    fn logged_urls_drop_credentials_and_queries() {
        assert_eq!(
            redact("https://user:secret@example.com/path?token=abc"),
            "https://example.com/path"
        );
    }

    async fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut encoder = GzipEncoder::new(Vec::new());
        encoder.write_all(raw).await.unwrap();
        encoder.shutdown().await.unwrap();
        encoder.into_inner()
    }

    async fn serve_once(response: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/fixture", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 4096];
            let _ = socket.read(&mut req).await;
            let _ = socket.write_all(&response).await;
            let _ = socket.shutdown().await;
        });
        (url, handle)
    }

    fn test_fetcher() -> XmlFetcher {
        let limiter = Arc::new(Mutex::new(RateLimiter::new(50, Duration::from_secs(1))));
        XmlFetcher::new(Logger::root(slog::Discard, o!()), "test", limiter).unwrap()
    }

    #[tokio::test]
    async fn fetch_xml_gzip_faults_reject_corrupt_truncated_non_utf8_and_bomb() {
        let fetcher = test_fetcher();

        // 1. Corrupt gzip bytes -> FetchError::Body
        let mut raw =
            b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\n".to_vec();
        raw.extend_from_slice(b"not-a-gzip-stream");
        let (url, server) = serve_once(raw).await;
        assert!(matches!(
            fetcher.fetch_xml_gzip(&url).await,
            Err(FetchError::Body { .. })
        ));
        server.await.unwrap();

        // 2. Truncated gzip stream -> FetchError::Body
        let valid_gz = gzip_bytes(b"<xml>hello weather station</xml>").await;
        let truncated = &valid_gz[..valid_gz.len() - 6];
        let mut raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            truncated.len()
        )
        .into_bytes();
        raw.extend_from_slice(truncated);
        let (url, server) = serve_once(raw).await;
        assert!(matches!(
            fetcher.fetch_xml_gzip(&url).await,
            Err(FetchError::Body { .. })
        ));
        server.await.unwrap();

        // 3. Invalid UTF-8 inside valid gzip -> FetchError::NotUtf8
        let non_utf8_gz = gzip_bytes(&[0xff, 0xfe, 0xfd, 0x80]).await;
        let mut raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            non_utf8_gz.len()
        )
        .into_bytes();
        raw.extend_from_slice(&non_utf8_gz);
        let (url, server) = serve_once(raw).await;
        assert!(matches!(
            fetcher.fetch_xml_gzip(&url).await,
            Err(FetchError::NotUtf8 { .. })
        ));
        server.await.unwrap();

        // 4. Gzip bomb expanding beyond MAX_DECOMPRESSED_BYTES (64 MiB) -> FetchError::TooLarge
        let mut encoder = GzipEncoder::new(Vec::new());
        let zeros = vec![0u8; 1024 * 1024];
        for _ in 0..65 {
            encoder.write_all(&zeros).await.unwrap();
        }
        encoder.shutdown().await.unwrap();
        let bomb = encoder.into_inner();
        assert!((bomb.len() as u64) < 1024 * 1024);
        let mut raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bomb.len()
        )
        .into_bytes();
        raw.extend_from_slice(&bomb);
        let (url, server) = serve_once(raw).await;
        assert!(matches!(
            fetcher.fetch_xml_gzip(&url).await,
            Err(FetchError::TooLarge {
                limit: MAX_DECOMPRESSED_BYTES,
                ..
            })
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn fetch_xml_limited_faults_reject_streaming_oversize_status_errors_and_abrupt_eof() {
        use tokio::net::TcpListener;
        let fetcher = test_fetcher();

        // 1. Streaming body exceeding limit without Content-Length -> FetchError::TooLarge
        let mut raw = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        raw.extend_from_slice(&vec![b'x'; 256]);
        let (url, server) = serve_once(raw).await;
        assert!(matches!(
            fetcher.fetch_xml_limited(&url, 64).await,
            Err(FetchError::TooLarge { limit: 64, .. })
        ));
        server.await.unwrap();

        // 2. HTTP 404 -> FetchError::Status(NOT_FOUND)
        let (url, server) = serve_once(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\nConnection: close\r\n\r\nmissing"
                .to_vec(),
        )
        .await;
        assert!(matches!(
            fetcher.fetch_xml_limited(&url, 1024).await,
            Err(FetchError::Status {
                status: StatusCode::NOT_FOUND,
                ..
            })
        ));
        server.await.unwrap();

        // 3. Abrupt EOF mid-body (declared Content-Length larger than transmitted bytes) -> FetchError::Body
        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npartial".to_vec(),
        )
        .await;
        assert!(matches!(
            fetcher.fetch_xml_limited(&url, 1024).await,
            Err(FetchError::Body { .. })
        ));
        server.await.unwrap();

        // 4. HTTP 500 across transient retries -> FetchError::Status(INTERNAL_SERVER_ERROR)
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/boom", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut req = [0u8; 4096];
                let _ = socket.read(&mut req).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail",
                    )
                    .await;
                let _ = socket.shutdown().await;
            }
        });
        assert!(matches!(
            fetcher.fetch_xml_limited(&url, 1024).await,
            Err(FetchError::Status {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                ..
            })
        ));
        server.abort();
    }

    #[test]
    fn decompress_gzip_limited_enforces_utf8_and_bounds() {
        assert!(matches!(
            decompress_gzip_limited(b"garbage", 1024),
            Err(FetchError::Body { .. })
        ));
    }

    #[test]
    fn size_limits_configuration_origin_rate_limiter_and_noaa_allowlist() {
        assert_eq!(MAX_RESPONSE_BYTES, 67_108_864);
        assert_eq!(MAX_FORECAST_XML_BYTES, 16_777_216);
        assert_eq!(MAX_DECOMPRESSED_BYTES, 67_108_864);

        let cli = Cli {
            sleep_interval: Some(3605),
            observation_history_hours: Some(4),
            retention_days: Some(7),
            s3_bucket: Some("archive-bucket".into()),
            s3_endpoint: Some("https://s3.local".into()),
            ..Cli::default()
        };
        let cfg = cli.configuration().unwrap();
        assert_eq!(cfg.retention, Duration::from_secs(7 * 86_400));
        let s3 = cfg.s3.unwrap();
        assert_eq!(s3.bucket, "archive-bucket");
        assert_eq!(s3.endpoint.as_deref(), Some("https://s3.local"));

        let empty_bucket = Cli {
            s3_bucket: Some(String::new()),
            s3_endpoint: Some("https://s3.local".into()),
            ..Cli::default()
        }
        .configuration()
        .unwrap();
        assert!(empty_bucket.s3.is_none());

        let empty_endpoint = Cli {
            s3_bucket: Some("archive-bucket".into()),
            s3_endpoint: Some(String::new()),
            ..Cli::default()
        }
        .configuration()
        .unwrap();
        assert_eq!(empty_endpoint.s3.unwrap().endpoint, None);

        assert!(validate_origin("http://user@oracle.test").is_err());
        assert!(validate_origin("http://:pass@oracle.test").is_err());
        assert!(validate_origin("http://oracle.test/path").is_err());

        let start = Instant::now();
        let mut limiter = RateLimiter::new(1, Duration::from_secs(10));
        limiter.last_refill = start;
        assert!(limiter.try_take(start).is_ok());
        // After 4s, 0.4 tokens have refilled; remaining 0.6 tokens take 6s (not 14s).
        let wait = limiter
            .try_take(start + Duration::from_secs(4))
            .unwrap_err();
        assert_eq!(wait, Duration::from_secs(6));

        let ok = Url::parse("https://aviationweather.gov/data/cache").unwrap();
        let http = Url::parse("http://aviationweather.gov/data/cache").unwrap();
        let with_user = Url::parse("https://user@aviationweather.gov/data").unwrap();
        let with_pass = Url::parse("https://:pass@aviationweather.gov/data").unwrap();
        let wrong_host = Url::parse("https://example.com/data").unwrap();
        assert!(is_allowed_noaa_url(&ok));
        assert!(!is_allowed_noaa_url(&http));
        assert!(!is_allowed_noaa_url(&with_user));
        assert!(!is_allowed_noaa_url(&with_pass));
        assert!(!is_allowed_noaa_url(&wrong_host));
    }

    #[tokio::test]
    async fn fetch_xml_shef_json_and_content_length_boundaries() {
        let fetcher = test_fetcher();

        // fetch_xml returns exact body
        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n<xml>1</xml>"
                .to_vec(),
        )
        .await;
        assert_eq!(fetcher.fetch_xml(&url).await.unwrap(), "<xml>1</xml>");
        server.await.unwrap();

        // get() exact Content-Length == limit succeeds; > limit fails before reading body
        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd".to_vec(),
        )
        .await;
        assert_eq!(fetcher.fetch_xml_limited(&url, 4).await.unwrap(), "abcd");
        server.await.unwrap();

        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n".to_vec(),
        )
        .await;
        assert!(matches!(
            fetcher.fetch_xml_limited(&url, 4).await,
            Err(FetchError::TooLarge { limit: 4, .. })
        ));
        server.await.unwrap();

        // fetch_bounded_evidence exact Content-Length == limit succeeds; > limit fails before reading body
        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwxyz".to_vec(),
        )
        .await;
        assert_eq!(
            fetcher.fetch_bounded_evidence(&url, 4).await.unwrap(),
            (200, "wxyz".to_string())
        );
        server.await.unwrap();

        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n".to_vec(),
        )
        .await;
        assert!(matches!(
            fetcher.fetch_bounded_evidence(&url, 4).await,
            Err(FetchError::TooLarge { limit: 4, .. })
        ));
        server.await.unwrap();

        // fetch_shef_json returns status+body and enforces 8 MiB limit
        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                .to_vec(),
        )
        .await;
        assert_eq!(
            fetcher.fetch_shef_json(&url).await.unwrap(),
            (200, "{\"ok\":true}".to_string())
        );
        server.await.unwrap();

        let (url, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 8388609\r\nConnection: close\r\n\r\n".to_vec(),
        )
        .await;
        assert!(matches!(
            fetcher.fetch_shef_json(&url).await,
            Err(FetchError::TooLarge {
                limit: 8_388_608,
                ..
            })
        ));
        server.await.unwrap();
    }
}
