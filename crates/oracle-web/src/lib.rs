//! HTML templates, embedded UI assets, and UI HTTP routes for the NOAA Oracle.
//!
//! This crate depends only on `oracle-weather` and a narrow [`WebState`] port
//! trait implemented by the `oracle` binary crate, keeping UI assets and
//! templates decoupled from signing, SQLite, and Nostr relay logic.

pub mod page_context;
pub mod port;
pub mod routes;
pub mod templates;

pub use port::{
    AttestationView, EventCounts, EventDetail, EventEntryView, EventForecastedView, EventLineView,
    EventListQuery, EventLookupError, EventObservedView, EventStatus, EventView, EventWeatherView,
    LineLevel, NextAttempt, OverdueEvent, SettlementBlock, WebState,
};
pub use routes::{OperatorView, WeatherKey, docs_router, ui_router, warm_caches};
pub use templates::assets::serve_asset;
pub use templates::fragments::{ObservationPeriod, WeatherDisplay};
