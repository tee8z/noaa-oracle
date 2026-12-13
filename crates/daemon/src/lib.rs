//! NOAA data daemon: collects source data as parquet, publishes it to the
//! oracle and S3, and keeps the local copy until it is published.

pub mod backfill;
mod coordinates;
mod domains;
pub mod keys;
mod parquet_file;
pub mod publish;
mod s3_storage;
pub mod source;
pub mod utils;

pub use coordinates::{
    CityWeather, StationCatalogEvidence, WeatherStation, get_coordinates,
    get_coordinates_with_evidence, split_cityweather,
};
pub use domains::*;
pub use s3_storage::S3Storage;
pub use utils::{
    Cli, ConfigError, Configuration, FetchError, MAX_FORECAST_XML_BYTES, RateLimiter, S3Settings,
    XmlFetcher, decompress_gzip_limited, parse_xml, redact, setup_logger,
};
