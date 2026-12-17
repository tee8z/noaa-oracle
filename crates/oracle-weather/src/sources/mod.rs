//! Data sources the oracle attests to.
//!
//! The pipeline is the same for every source: a daemon publishes parquet
//! files, the oracle reads them, and at the signing date the oracle ranks
//! entries and attests the winning outcome. Only three things depend on the
//! source, and [`OutcomeSource`] captures them:
//!
//! 1. which targets an event may watch (weather stations, tide gauges, ...),
//! 2. which metrics can be predicted and what "par" means for each, and
//! 3. the baseline (forecast) and observed value of each metric per target
//!    over an event's observation window.
//!
//! Entries predict `Over`, `Par`, or `Under` the baseline for chosen
//! `(target, metric)` pairs, and [`crate::scoring`] turns readings into
//! scores the same way for every source.
//!
//! To add a source: implement [`OutcomeSource`] next to [`noaa`] and register
//! it in `startup.rs` where [`Sources::new`] is called. Events select it with
//! `"source": "<id>"` and entries use generic picks. Readings must be
//! deterministic for a given set of published files, because the
//! attestation is final. The attestation contract itself is in
//! `docs/attestation.md`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::{fmt, sync::Arc};
use time::OffsetDateTime;
use utoipa::ToSchema;

pub mod noaa;

pub use noaa::NoaaWeather;

/// Stable identifier stored with each event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SourceId(&'static str);

impl SourceId {
    pub const fn new(id: &'static str) -> Self {
        Self(id)
    }

    pub fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// How an observed value compares with the baseline for a `Par` prediction.
/// `Over` and `Under` always compare the raw values. Published by
/// `GET /oracle/sources` as `{"rule": "within", "tolerance": 0.1}`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, ToSchema)]
#[serde(tag = "rule", content = "tolerance", rename_all = "snake_case")]
pub enum ParRule {
    /// Par when the values are equal.
    Exact,
    /// Values are rounded to whole units before every comparison.
    Rounded,
    /// Par when `|observed - baseline| <= tolerance`.
    Within(f64),
    /// Par when the angular distance on a 360° compass is within the tolerance.
    Compass(f64),
    /// Categorical phase prediction (`Dry` | `Rain` | `Mix` | `Snow`): exact match
    /// earns 10 points when agreeing with the forecast phase or 20 points on an upset.
    Categorical,
}

/// A metric a source can score.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, ToSchema)]
pub struct Metric {
    /// Stable wire and storage name, e.g. `temp_high`.
    pub id: &'static str,
    /// The fixed rule, used by events scored with `fixed` rules.
    pub par: ParRule,
    /// Whether events can score this metric against fitted lines
    /// (`lines` rules).
    pub calibrated: bool,
}

/// The time range an event watches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObservationWindow {
    pub start: OffsetDateTime,
    pub end: OffsetDateTime,
}

/// Baseline and observation for one metric at one target. `None` means the
/// source has no value; these readings earn no provisional points and cannot
/// authorize settlement for an enabled metric.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Reading {
    pub target: String,
    /// A [`Metric::id`] of the source.
    pub metric: String,
    pub baseline: Option<f64>,
    pub observed: Option<f64>,
}

/// Where an event's line for one metric at one target sits on the miss
/// `observed - baseline`: Under below `lower`, Over above `upper`.
#[derive(Clone, Debug, PartialEq)]
pub struct LineCuts {
    pub target: String,
    /// A [`Metric::id`] of the source.
    pub metric: String,
    pub lower: f64,
    pub upper: f64,
}

/// The baseline an event would settle against for one metric at one target,
/// as the source can tell before the event exists. `value` is `None` when
/// the source has none; `reason` then says why.
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedBaseline {
    pub target: String,
    /// A [`Metric::id`] of the source.
    pub metric: String,
    pub value: Option<f64>,
    pub reason: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("invalid target {target:?}: {reason}")]
    InvalidTarget { target: String, reason: String },
    #[error("source data is unavailable: {0}")]
    Unavailable(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The published observations do not cover the window, so the event
    /// cannot settle until they do. Shown as [`Self::Unavailable`] is; kept
    /// apart so monitoring can tell it from a fault in the oracle.
    #[error("source data is unavailable: {0}")]
    Coverage(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("settlement blocked: {0}")]
    SettlementBlocked(String),
    /// The source has no baseline for a scored target and metric. The
    /// baseline is fixed when the window opens, so no later read can change
    /// this: the event can never be attested.
    #[error("no baseline exists for {0}, so the event can never be attested")]
    BaselineUnavailable(String),
    #[error(
        "settlement blocked by observation quality: {rejected_reports} rejected reports, {unverified_reports} unverified reports"
    )]
    DataQuality {
        rejected_reports: u64,
        unverified_reports: u64,
    },
}

#[async_trait]
pub trait OutcomeSource: Send + Sync {
    fn id(&self) -> SourceId;

    /// Every metric this source can score.
    fn metrics(&self) -> &'static [Metric];

    /// Metrics an event scores when it names none. All by default.
    fn default_metrics(&self) -> Vec<&'static str> {
        self.metrics().iter().map(|metric| metric.id).collect()
    }

    /// Rejects target ids the source cannot read. Called before a target is
    /// stored or used in a query.
    fn validate_target(&self, target: &str) -> Result<(), SourceError>;

    /// Provisional readings for display and progress scoring. Missing data
    /// does not establish a settlement outcome.
    async fn readings(
        &self,
        window: ObservationWindow,
        targets: &[String],
    ) -> Result<Vec<Reading>, SourceError>;

    /// Readings a line pass fits history from: the provisional ones, unless
    /// the source can give history a baseline they lack.
    async fn line_readings(
        &self,
        window: ObservationWindow,
        targets: &[String],
    ) -> Result<Vec<Reading>, SourceError> {
        self.readings(window, targets).await
    }

    /// Fresh, validated readings suitable for an irreversible signature.
    /// Implementations must verify provenance and complete collection coverage.
    /// Source problems that cannot affect `metrics`, the metrics the event
    /// scores, need not hold settlement.
    async fn settlement_readings(
        &self,
        _window: ObservationWindow,
        _targets: &[String],
        _required_collected_after: OffsetDateTime,
        _metrics: &[String],
    ) -> Result<Vec<Reading>, SourceError> {
        Err(SourceError::SettlementBlocked(
            "this source has no verified settlement reader".into(),
        ))
    }

    /// [`Self::settlement_readings`] for an event scored against `lines`. A
    /// pair whose reports leave a longer outage than settlement tolerates may
    /// still settle when the value they give already decides its line: a
    /// maximum past the upper cut, or a minimum past the lower one, which no
    /// missing report can move back. Sources without the check ignore `lines`.
    async fn settlement_readings_with_lines(
        &self,
        window: ObservationWindow,
        targets: &[String],
        required_collected_after: OffsetDateTime,
        metrics: &[String],
        _lines: &[LineCuts],
    ) -> Result<Vec<Reading>, SourceError> {
        self.settlement_readings(window, targets, required_collected_after, metrics)
            .await
    }

    /// The baseline each of `targets` would settle against, per metric, if
    /// an event over `window` were created now. Event creation refuses a
    /// target and metric without one. Sources that cannot tell return
    /// nothing, and creation is not checked.
    async fn planned_baselines(
        &self,
        _window: ObservationWindow,
        _targets: &[String],
    ) -> Result<Vec<PlannedBaseline>, SourceError> {
        Ok(vec![])
    }

    /// Whether an event over `window` scoring `metrics` can be attested from
    /// whole source periods, or why not. By default, windows of at least a
    /// day.
    fn check_window(&self, window: ObservationWindow, metrics: &[String]) -> Result<(), String> {
        let _ = metrics;
        if window.end - window.start >= time::Duration::DAY {
            Ok(())
        } else {
            Err("the observation window must be at least 24 hours".into())
        }
    }

    /// Every target the source tracks, for fitting lines. Empty when the
    /// source has no line history.
    async fn line_targets(&self) -> Result<Vec<String>, SourceError> {
        Ok(vec![])
    }

    fn metric(&self, id: &str) -> Option<Metric> {
        self.metrics()
            .iter()
            .copied()
            .find(|metric| metric.id == id)
    }
}

/// The registered sources. Events record which source they use; loading an
/// event for an unregistered source fails closed.
#[derive(Clone)]
pub struct Sources {
    sources: Vec<Arc<dyn OutcomeSource>>,
}

impl Sources {
    /// `default` serves events that name no source.
    pub fn new(
        default: Arc<dyn OutcomeSource>,
        others: impl IntoIterator<Item = Arc<dyn OutcomeSource>>,
    ) -> Self {
        Self {
            sources: std::iter::once(default).chain(others).collect(),
        }
    }

    pub fn all(&self) -> impl Iterator<Item = &Arc<dyn OutcomeSource>> {
        self.sources.iter()
    }

    pub fn default_source(&self) -> &Arc<dyn OutcomeSource> {
        &self.sources[0]
    }

    pub fn get(&self, id: &str) -> Option<&Arc<dyn OutcomeSource>> {
        self.sources
            .iter()
            .find(|source| source.id().as_str() == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn par_rules_have_a_stable_encoding() {
        let encode = |rule| serde_json::to_string(&rule).unwrap();
        assert_eq!(encode(ParRule::Exact), r#"{"rule":"exact"}"#);
        assert_eq!(encode(ParRule::Rounded), r#"{"rule":"rounded"}"#);
        assert_eq!(
            encode(ParRule::Within(0.1)),
            r#"{"rule":"within","tolerance":0.1}"#
        );
        assert_eq!(
            encode(ParRule::Compass(22.0)),
            r#"{"rule":"compass","tolerance":22.0}"#
        );
    }
}
