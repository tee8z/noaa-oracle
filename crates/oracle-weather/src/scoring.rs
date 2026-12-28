//! Source-independent scoring, ranking, and outcome encoding.
//!
//! The outcome list is a contract with the coordinator, which rebuilds it
//! with the same `(entries, places)` permutation order to assign payouts by
//! outcome index. Entry index `i` is the `i`-th entry in id order.

use itertools::Itertools;
use serde::{Deserialize, Serialize};
use std::cmp::{Ordering, Reverse};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::sources::{ParRule, Reading};

/// A prediction relative to the baseline (for numeric metrics: `Over`, `Par`,
/// `Under`), or an explicit precipitation phase (for categorical `precip_phase`:
/// `Dry`, `Rain`, `Mix`, `Snow`). Stored lowercase in SQLite.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub enum ValueOptions {
    Over,
    /// Matches the baseline within the metric's par rule
    Par,
    Under,
    Dry,
    Rain,
    Mix,
    Snow,
}

impl ValueOptions {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Over => "over",
            Self::Par => "par",
            Self::Under => "under",
            Self::Dry => "dry",
            Self::Rain => "rain",
            Self::Mix => "mix",
            Self::Snow => "snow",
        }
    }

    pub fn from_storage(value: &str) -> Option<Self> {
        [
            Self::Over,
            Self::Par,
            Self::Under,
            Self::Dry,
            Self::Rain,
            Self::Mix,
            Self::Snow,
        ]
        .into_iter()
        .find(|option| option.as_str() == value)
    }

    pub const fn is_categorical(self) -> bool {
        matches!(self, Self::Dry | Self::Rain | Self::Mix | Self::Snow)
    }

    pub const fn as_phase(self) -> Option<noaa_oracle_core::precip_phase::PrecipPhase> {
        use noaa_oracle_core::precip_phase::PrecipPhase;
        match self {
            Self::Dry => Some(PrecipPhase::Dry),
            Self::Rain => Some(PrecipPhase::Rain),
            Self::Mix => Some(PrecipPhase::Mix),
            Self::Snow => Some(PrecipPhase::Snow),
            Self::Over | Self::Par | Self::Under => None,
        }
    }
}

impl std::fmt::Display for ValueOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where Par sits on the miss `observed - baseline`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Band {
    pub lower: f64,
    pub upper: f64,
}

impl Band {
    /// The outcome of a miss. Both cuts belong to Par.
    pub fn outcome(self, miss: f64) -> ValueOptions {
        if miss < self.lower {
            ValueOptions::Under
        } else if miss > self.upper {
            ValueOptions::Over
        } else {
            ValueOptions::Par
        }
    }
}

/// Points under `fixed` rules.
pub const OVER_OR_UNDER_POINTS: u64 = 10;
pub const PAR_POINTS: u64 = 20;
/// Points for any right pick under `lines` rules.
pub const LINE_POINTS: u64 = 10;
/// Showdown scoring (in tenths of a point: 100 = 10.0 pts, 150 = 15.0 pts).
pub const SHOWDOWN_BASE_TENTHS: u64 = 100;
pub const SHOWDOWN_MAX_BONUS_TENTHS: u64 = 50;
pub const SHOWDOWN_CAPTAIN_MULTIPLIER: u64 = 2;
/// Bonus tenths per half-band past the cut on Over/Under (reaches max 50 at 4 half-bands).
pub const SHOWDOWN_OU_SCALE: f64 = 12.5;
/// Floor on half-band width so tiny/degenerate bands keep finite, well-scaled bonuses.
pub const SHOWDOWN_MIN_HALF_WIDTH: f64 = 0.25;

/// Streak base-score packing: `alive_bonus + best_streak * 10_000 + best_margin`.
/// Max margin across 52 rounds at +50 tenths/round is 2,600 (< 10_000).
pub const STREAK_MARGIN_SCALE: u64 = 10_000;
/// Bonus added to surviving entries in elimination modes (`strikes_allowed > 0`)
/// so active survivors always outrank eliminated entries with equal streak counts.
pub const STREAK_ALIVE_BONUS: u64 = 10_000_000;
/// Bounds on configurable Streak season parameters.
pub const MIN_STREAK_ROUNDS: u32 = 2;
pub const MAX_STREAK_ROUNDS: u32 = 52;
pub const MIN_STREAK_ROUND_INTERVAL_SECS: u64 = 12 * 60 * 60;
pub const MAX_STREAK_ROUND_INTERVAL_SECS: u64 = 14 * 24 * 60 * 60;
pub const MAX_STREAK_STRIKES: u32 = 3;

/// How an event scores its picks. Chosen when the event is created and
/// stored with it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScoringRules {
    /// Each metric's fixed Par rule (see `GET /oracle/sources`). Par earns
    /// 20 points, a right Over or Under 10.
    #[default]
    Fixed,
    /// The event's lines, fixed when it was created: exactly one of Over,
    /// Par, and Under happens for each pick, and the right one earns 10.
    Lines,
    /// DFS Showdown against the event's frozen lines: each right pick earns
    /// 10.0–15.0 points (stored as integer tenths, 100–150) based on margin
    /// past the cut or Par bullseye closeness, and each entry stars one 2×
    /// Captain pick.
    Showdown,
    /// Nine picks across five stations, ranked by fraction of surviving points.
    ShowdownAdjusted,
    /// Multi-round weekly Streak / Survivor against per-round frozen lines:
    /// surviving players submit 1 pick per round; longest streak (with
    /// cumulative margin-of-victory tiebreaker) wins the pool.
    Streak,
}

impl ScoringRules {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Lines => "lines",
            Self::Showdown => "showdown",
            Self::ShowdownAdjusted => "showdown_adjusted",
            Self::Streak => "streak",
        }
    }

    pub fn from_storage(value: &str) -> Option<Self> {
        [
            Self::Fixed,
            Self::Lines,
            Self::Showdown,
            Self::ShowdownAdjusted,
            Self::Streak,
        ]
        .into_iter()
        .find(|rules| rules.as_str() == value)
    }

    /// Whether this scoring rule freezes and scores against per-target lines.
    pub fn uses_lines(self) -> bool {
        matches!(
            self,
            Self::Lines | Self::Showdown | Self::ShowdownAdjusted | Self::Streak
        )
    }

    /// Whether this scoring rule runs multi-round weekly Streak / Survivor picks.
    pub fn is_streak(self) -> bool {
        matches!(self, Self::Streak)
    }

    /// Format a `base_score` for human display (`63.4` for Showdown, `4w (+12.5)` for Streak,
    /// `50` otherwise).
    pub fn format_points(self, base_score: u64) -> String {
        match self {
            Self::ShowdownAdjusted => format!("{:.2}%", base_score as f64 / 3780.0),
            Self::Showdown => format!("{}.{}", base_score / 10, base_score % 10),
            Self::Streak => {
                let packed = base_score % STREAK_ALIVE_BONUS;
                let streak = packed / STREAK_MARGIN_SCALE;
                let margin = packed % STREAK_MARGIN_SCALE;
                if margin == 0 {
                    format!("{streak}w")
                } else {
                    format!("{streak}w (+{}.{})", margin / 10, margin % 10)
                }
            }
            Self::Fixed | Self::Lines => base_score.to_string(),
        }
    }
}

/// How each weekly Streak pick is judged against the round's calibrated line band.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StreakPickMode {
    /// Binary "Avoid One Tail" on the calibrated 3-way line band (~67% win rate):
    /// `not_under` wins on Par or Over (`miss >= lower`), `not_over` wins on Par or Under
    /// (`miss <= upper`).
    #[default]
    AvoidTail,
}

impl StreakPickMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AvoidTail => "avoid_tail",
        }
    }

    pub fn from_storage(value: &str) -> Option<Self> {
        [Self::AvoidTail]
            .into_iter()
            .find(|mode| mode.as_str() == value)
    }
}

/// A single weekly pick direction in a Streak / Survivor round.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StreakPrediction {
    /// Avoid Under: wins when `observed - baseline >= lower` (Par or Over).
    NotUnder,
    /// Avoid Over: wins when `observed - baseline <= upper` (Par or Under).
    NotOver,
}

impl StreakPrediction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotUnder => "not_under",
            Self::NotOver => "not_over",
        }
    }

    pub fn from_storage(value: &str) -> Option<Self> {
        [Self::NotUnder, Self::NotOver]
            .into_iter()
            .find(|pred| pred.as_str() == value)
    }
}

/// Settlement outcome of a single Streak round pick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StreakPickOutcome {
    #[default]
    Pending,
    Win,
    Loss,
    /// Station observation/baseline unavailable past round grace: survives with no strike.
    Push,
}

impl StreakPickOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Win => "win",
            Self::Loss => "loss",
            Self::Push => "push",
        }
    }

    pub fn from_storage(value: &str) -> Option<Self> {
        [Self::Pending, Self::Win, Self::Loss, Self::Push]
            .into_iter()
            .find(|outcome| outcome.as_str() == value)
    }
}

/// Why an entry was eliminated from a Streak competition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StreakEliminationReason {
    Loss,
    MissedPick,
}

impl StreakEliminationReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loss => "loss",
            Self::MissedPick => "missed_pick",
        }
    }

    pub fn from_storage(value: &str) -> Option<Self> {
        [Self::Loss, Self::MissedPick]
            .into_iter()
            .find(|reason| reason.as_str() == value)
    }
}

/// Configurable season parameters for a `streak` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StreakConfig {
    /// Total rounds in the season (2–52, typically 12 weeks).
    pub total_rounds: u32,
    /// Cadence between consecutive rounds in seconds (12h–14d, default 604800 = 7d).
    pub round_interval_secs: u64,
    /// Duration of each round's NOAA observation window in seconds (e.g. 86400 = 24h).
    pub observation_window_secs: u64,
    /// Elimination mode: `1` = 1-Strike Survivor (default), `2` = 2-Strike Mulligan,
    /// `0` = ESPN Streak Reset (a loss resets current streak to 0; missed pick eliminates).
    #[serde(default = "default_strikes_allowed")]
    pub strikes_allowed: u32,
    /// How picks are scored against the round's calibrated band.
    #[serde(default)]
    pub pick_mode: StreakPickMode,
}

fn default_strikes_allowed() -> u32 {
    1
}

/// Per-entry standing tracked across rounds of a Streak event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StreakStanding {
    pub entry_id: Uuid,
    pub alive: bool,
    pub strikes: u32,
    pub current_streak: u32,
    pub current_margin: u64,
    pub best_streak: u32,
    pub best_margin: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eliminated_round: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elimination_reason: Option<StreakEliminationReason>,
}

impl StreakStanding {
    pub fn initial(entry_id: Uuid) -> Self {
        Self {
            entry_id,
            alive: true,
            strikes: 0,
            current_streak: 0,
            current_margin: 0,
            best_streak: 0,
            best_margin: 0,
            eliminated_round: None,
            elimination_reason: None,
        }
    }
}

/// What one pick is scored against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PickRule {
    Fixed(ParRule),
    Line(Band),
    Showdown(Band),
    CategoricalLine,
    CategoricalShowdown,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One prediction in an entry: `prediction` for `metric` at `target`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Pick {
    pub target: String,
    pub metric: String,
    pub prediction: ValueOptions,
    /// Marks the entry's 2× Captain pick under `showdown` rules.
    #[serde(default, skip_serializing_if = "is_false")]
    pub captain: bool,
}

/// Points for one prediction. Returns 0 when either value is missing.
pub fn points(prediction: &ValueOptions, rule: ParRule, reading: &Reading) -> u64 {
    let (Some(mut baseline), Some(mut observed)) = (reading.baseline, reading.observed) else {
        return 0;
    };
    if !baseline.is_finite() || !observed.is_finite() {
        return 0;
    }
    if rule == ParRule::Categorical {
        let Some(predicted) = prediction.as_phase() else {
            return 0;
        };
        let (Some(base_phase), Some(obs_phase)) = (
            noaa_oracle_core::precip_phase::PrecipPhase::from_f64(baseline),
            noaa_oracle_core::precip_phase::PrecipPhase::from_f64(observed),
        ) else {
            return 0;
        };
        return if predicted == obs_phase {
            if obs_phase == base_phase {
                OVER_OR_UNDER_POINTS
            } else {
                PAR_POINTS
            }
        } else {
            0
        };
    }
    if rule == ParRule::Rounded {
        baseline = baseline.round();
        observed = observed.round();
    }
    let par = match rule {
        ParRule::Exact | ParRule::Rounded => observed == baseline,
        ParRule::Within(tolerance) => (observed - baseline).abs() <= tolerance,
        ParRule::Compass(tolerance) => {
            let difference = (observed - baseline).abs() % 360.0;
            difference.min(360.0 - difference) <= tolerance
        }
        ParRule::Categorical => unreachable!(),
    };
    match (prediction, observed.partial_cmp(&baseline)) {
        (ValueOptions::Par, _) if par => PAR_POINTS,
        (ValueOptions::Over, Some(Ordering::Greater))
        | (ValueOptions::Under, Some(Ordering::Less)) => OVER_OR_UNDER_POINTS,
        _ => 0,
    }
}

/// Points for one prediction against a line: [`LINE_POINTS`] when the miss
/// `observed - baseline` falls on the predicted side of it. Returns 0 when
/// either value is missing.
pub fn line_points(prediction: &ValueOptions, band: Band, reading: &Reading) -> u64 {
    match (reading.baseline, reading.observed) {
        (Some(baseline), Some(observed))
            if baseline.is_finite()
                && observed.is_finite()
                && band.outcome(observed - baseline) == *prediction =>
        {
            LINE_POINTS
        }
        _ => 0,
    }
}

/// Points (in integer tenths) for one prediction under `showdown` rules:
/// 100 base tenths (10.0 pts) plus up to 50 bonus tenths (+5.0 pts), doubled
/// when `captain` is true. Returns 0 when wrong or either value is missing.
pub fn showdown_points(
    prediction: &ValueOptions,
    band: Band,
    reading: &Reading,
    captain: bool,
) -> u64 {
    let (Some(baseline), Some(observed)) = (reading.baseline, reading.observed) else {
        return 0;
    };
    if !baseline.is_finite() || !observed.is_finite() {
        return 0;
    }
    let miss = observed - baseline;
    let actual = band.outcome(miss);
    if actual != *prediction {
        return 0;
    }
    let half = ((band.upper - band.lower) / 2.0).max(SHOWDOWN_MIN_HALF_WIDTH);
    let bonus_tenths = match actual {
        ValueOptions::Par => {
            let mid = (band.lower + band.upper) / 2.0;
            let closeness = (1.0 - (miss - mid).abs() / half).clamp(0.0, 1.0);
            (SHOWDOWN_MAX_BONUS_TENTHS as f64 * closeness).round() as u64
        }
        ValueOptions::Over => (((miss - band.upper) / half) * SHOWDOWN_OU_SCALE)
            .clamp(0.0, SHOWDOWN_MAX_BONUS_TENTHS as f64)
            .round() as u64,
        ValueOptions::Under => (((band.lower - miss) / half) * SHOWDOWN_OU_SCALE)
            .clamp(0.0, SHOWDOWN_MAX_BONUS_TENTHS as f64)
            .round() as u64,
        ValueOptions::Dry | ValueOptions::Rain | ValueOptions::Mix | ValueOptions::Snow => {
            return 0;
        }
    };
    let tenths = SHOWDOWN_BASE_TENTHS + bonus_tenths.min(SHOWDOWN_MAX_BONUS_TENTHS);
    if captain {
        tenths * SHOWDOWN_CAPTAIN_MULTIPLIER
    } else {
        tenths
    }
}

/// Miss cuts at which a `showdown` pair's score is already locked at the
/// maximum +5.0 bonus despite a sensor outage: missing reports can only push a
/// maximum higher or a minimum lower, so past these cuts neither the side nor
/// the bonus tenths can change.
pub fn showdown_settled_cuts(band: Band) -> (f64, f64) {
    let half = ((band.upper - band.lower) / 2.0).max(SHOWDOWN_MIN_HALF_WIDTH);
    let cap_reach = (SHOWDOWN_MAX_BONUS_TENTHS as f64 / SHOWDOWN_OU_SCALE) * half;
    (band.lower - cap_reach, band.upper + cap_reach)
}

/// Evaluates one weekly Streak `avoid_tail` pick against `band` and `reading`.
///
/// Returns `None` when baseline or observed is missing or non-finite.
/// Otherwise returns `Some((won, margin_tenths))` where `margin_tenths` is in
/// `0..=50` on a winning pick (distance inside the winning region normalized by
/// half-band width, capped at 4 half-bands past the losing cut) and `0` on a loss.
pub fn streak_pick_result(
    prediction: StreakPrediction,
    pick_mode: StreakPickMode,
    band: Band,
    reading: &Reading,
) -> Option<(bool, u64)> {
    let (Some(baseline), Some(observed)) = (reading.baseline, reading.observed) else {
        return None;
    };
    if !baseline.is_finite() || !observed.is_finite() {
        return None;
    }
    let miss = observed - baseline;
    let half = ((band.upper - band.lower) / 2.0).max(SHOWDOWN_MIN_HALF_WIDTH);
    match pick_mode {
        StreakPickMode::AvoidTail => match prediction {
            StreakPrediction::NotUnder => {
                if miss >= band.lower {
                    let margin = (((miss - band.lower) / half) * SHOWDOWN_OU_SCALE)
                        .clamp(0.0, SHOWDOWN_MAX_BONUS_TENTHS as f64)
                        .round() as u64;
                    Some((true, margin.min(SHOWDOWN_MAX_BONUS_TENTHS)))
                } else {
                    Some((false, 0))
                }
            }
            StreakPrediction::NotOver => {
                if miss <= band.upper {
                    let margin = (((band.upper - miss) / half) * SHOWDOWN_OU_SCALE)
                        .clamp(0.0, SHOWDOWN_MAX_BONUS_TENTHS as f64)
                        .round() as u64;
                    Some((true, margin.min(SHOWDOWN_MAX_BONUS_TENTHS)))
                } else {
                    Some((false, 0))
                }
            }
        },
    }
}

/// Miss cuts at which an `avoid_tail` Streak pair is already decided at the
/// maximum +5.0 margin despite a sensor outage.
pub fn streak_settled_cuts(band: Band) -> (f64, f64) {
    let half = ((band.upper - band.lower) / 2.0).max(SHOWDOWN_MIN_HALF_WIDTH);
    let cap_reach = (SHOWDOWN_MAX_BONUS_TENTHS as f64 / SHOWDOWN_OU_SCALE) * half;
    let low_cut = band.lower.min(band.upper - cap_reach);
    let high_cut = band.upper.max(band.lower + cap_reach);
    (low_cut, high_cut)
}

/// Applies one settled round outcome to `standing` in place.
///
/// `outcome = None` means the entry failed to submit a pick before the round's
/// observation window started: the entry is immediately eliminated regardless
/// of `strikes_allowed`.
///
/// `strikes_allowed == 0` is ESPN Streak Reset mode (a loss resets `current_streak`
/// and `current_margin` to 0 while keeping the player alive).
/// `strikes_allowed >= 1` is Survivor mode (strikes accumulate until
/// `strikes >= strikes_allowed`, eliminating the player).
pub fn apply_streak_round(
    standing: &mut StreakStanding,
    round_number: u32,
    strikes_allowed: u32,
    outcome: Option<(StreakPickOutcome, u64)>,
) {
    if !standing.alive {
        return;
    }
    match outcome {
        None => {
            standing.alive = false;
            standing.current_streak = 0;
            standing.current_margin = 0;
            standing.eliminated_round = Some(round_number);
            standing.elimination_reason = Some(StreakEliminationReason::MissedPick);
        }
        Some((StreakPickOutcome::Win, margin_tenths)) => {
            standing.current_streak = standing.current_streak.saturating_add(1);
            standing.current_margin = standing.current_margin.saturating_add(margin_tenths);
            if (standing.current_streak, standing.current_margin)
                > (standing.best_streak, standing.best_margin)
            {
                standing.best_streak = standing.current_streak;
                standing.best_margin = standing.current_margin;
            }
        }
        Some((StreakPickOutcome::Loss, _)) => {
            if strikes_allowed == 0 {
                standing.current_streak = 0;
                standing.current_margin = 0;
            } else {
                standing.strikes = standing.strikes.saturating_add(1);
                if standing.strikes >= strikes_allowed {
                    standing.alive = false;
                    standing.eliminated_round = Some(round_number);
                    standing.elimination_reason = Some(StreakEliminationReason::Loss);
                }
            }
        }
        Some((StreakPickOutcome::Push | StreakPickOutcome::Pending, _)) => {
            // Unattestable station push: player survives with streak and strikes unchanged.
        }
    }
}

/// Packs a [`StreakStanding`] into the oracle's deterministic `base_score` so
/// standard descending-`base_score`, ascending-UUIDv7 ranking selects the winner:
///
/// - In Survivor mode (`strikes_allowed > 0`), surviving entries outrank eliminated
///   entries via [`STREAK_ALIVE_BONUS`].
/// - Primary rank is `best_streak`, broken by cumulative `best_margin`.
/// - Returns `0` when the entry has no wins and is not an active survivor of a
///   settled round (so a Round 1 total wipeout where every player loses attests
///   the refund-all outcome).
pub fn streak_base_score(
    standing: &StreakStanding,
    strikes_allowed: u32,
    settled_rounds: u32,
) -> u64 {
    let alive_survivor = strikes_allowed > 0 && standing.alive && settled_rounds > 0;
    if standing.best_streak == 0 && !alive_survivor {
        return 0;
    }
    let alive_part = if alive_survivor {
        STREAK_ALIVE_BONUS
    } else {
        0
    };
    alive_part
        + u64::from(standing.best_streak) * STREAK_MARGIN_SCALE
        + standing.best_margin.min(STREAK_MARGIN_SCALE - 1)
}

/// Whether a Streak season is ready to attest after `settled_round` finishes.
///
/// - Final round settled: always complete.
/// - Survivor mode (`strikes_allowed > 0`): completes early as soon as `<= 1`
///   player remains alive (even for multi-place pools, every eliminated player's
///   rank is already frozen).
/// - ESPN Reset mode (`strikes_allowed == 0`): completes early only if all
///   players have been eliminated via missed picks (`alive_count == 0`).
pub fn streak_season_complete(
    standings: &[StreakStanding],
    settled_round: u32,
    total_rounds: u32,
    strikes_allowed: u32,
) -> bool {
    if settled_round >= total_rounds {
        return true;
    }
    let alive_count = standings.iter().filter(|s| s.alive).count();
    if strikes_allowed > 0 {
        alive_count <= 1
    } else {
        alive_count == 0
    }
}

/// Points for one categorical prediction (`precip_phase`) under `lines` rules:
/// [`LINE_POINTS`] (10) for an exact phase match when both baseline and
/// observed phases are valid; 0 otherwise.
pub fn categorical_line_points(prediction: &ValueOptions, reading: &Reading) -> u64 {
    let (Some(baseline), Some(observed)) = (reading.baseline, reading.observed) else {
        return 0;
    };
    if !baseline.is_finite() || !observed.is_finite() {
        return 0;
    }
    let Some(predicted) = prediction.as_phase() else {
        return 0;
    };
    let (Some(_base_phase), Some(obs_phase)) = (
        noaa_oracle_core::precip_phase::PrecipPhase::from_f64(baseline),
        noaa_oracle_core::precip_phase::PrecipPhase::from_f64(observed),
    ) else {
        return 0;
    };
    if predicted == obs_phase {
        LINE_POINTS
    } else {
        0
    }
}

/// Points (in integer tenths) for one categorical prediction (`precip_phase`)
/// under `showdown` rules: 100 tenths (10.0 pts) for an exact phase match when
/// observed matches NOAA's baseline phase, or 150 tenths (15.0 pts) for
/// calling a phase upset (`observed != baseline`), doubled when `captain` is
/// true. Returns 0 when wrong or either value is missing/invalid.
pub fn categorical_showdown_points(
    prediction: &ValueOptions,
    reading: &Reading,
    captain: bool,
) -> u64 {
    let (Some(baseline), Some(observed)) = (reading.baseline, reading.observed) else {
        return 0;
    };
    if !baseline.is_finite() || !observed.is_finite() {
        return 0;
    }
    let Some(predicted) = prediction.as_phase() else {
        return 0;
    };
    let (Some(base_phase), Some(obs_phase)) = (
        noaa_oracle_core::precip_phase::PrecipPhase::from_f64(baseline),
        noaa_oracle_core::precip_phase::PrecipPhase::from_f64(observed),
    ) else {
        return 0;
    };
    if predicted != obs_phase {
        return 0;
    }
    let tenths = if obs_phase == base_phase {
        SHOWDOWN_BASE_TENTHS
    } else {
        SHOWDOWN_BASE_TENTHS + SHOWDOWN_MAX_BONUS_TENTHS
    };
    if captain {
        tenths * SHOWDOWN_CAPTAIN_MULTIPLIER
    } else {
        tenths
    }
}

pub fn pick_points(
    prediction: &ValueOptions,
    rule: PickRule,
    reading: &Reading,
    captain: bool,
) -> u64 {
    match rule {
        PickRule::Fixed(rule) => points(prediction, rule, reading),
        PickRule::Line(band) => line_points(prediction, band, reading),
        PickRule::Showdown(band) => showdown_points(prediction, band, reading, captain),
        PickRule::CategoricalLine => categorical_line_points(prediction, reading),
        PickRule::CategoricalShowdown => categorical_showdown_points(prediction, reading, captain),
    }
}

/// Base score of an entry: the sum of its picks' points, counting only
/// metrics enabled for the event. `rule` gives the rule for a target and
/// metric; a pick without one earns nothing.
pub fn base_score(
    picks: &[Pick],
    readings: &[Reading],
    enabled: &[String],
    rule: impl Fn(&str, &str) -> Option<PickRule>,
) -> u64 {
    picks
        .iter()
        .filter(|pick| enabled.contains(&pick.metric))
        .filter_map(|pick| {
            let rule = rule(&pick.target, &pick.metric)?;
            let reading = readings
                .iter()
                .find(|reading| reading.target == pick.target && reading.metric == pick.metric)?;
            Some(pick_points(&pick.prediction, rule, reading, pick.captain))
        })
        .sum()
}

/// Exact adjusted Showdown rank for a nine-pick entry with at most six
/// void picks (one failed station across 3..=6 metrics). A surviving Captain
/// contributes two units of possible points. 2520 is divisible by every
/// possible surviving weight (3 through 10), so equal fractions tie and
/// close fractions retain their ordering.
pub fn adjusted_showdown_rank(
    earned_tenths: u64,
    surviving_picks: usize,
    captain_survived: bool,
) -> Option<u64> {
    if !(3..=9).contains(&surviving_picks) {
        return None;
    }
    let weight = surviving_picks as u64 + u64::from(captain_survived);
    (earned_tenths <= 150 * weight).then(|| earned_tenths * (2520 / weight))
}

#[derive(Debug, thiserror::Error)]
#[error("entry {0} is not a UUIDv7")]
pub struct NotUuidV7(pub Uuid);

/// Stored score: `max(1, base) * 10_000`.
///
/// Equal point totals have equal displayed scores. Ranking separately uses
/// the complete UUIDv7 in ascending order, so timestamp boundaries cannot
/// let a later entry win a tie. The positive-zero convention is retained.
pub fn total_score(entry_id: Uuid, base_score: u64) -> Result<i64, NotUuidV7> {
    if entry_id.get_version_num() != 7 {
        return Err(NotUuidV7(entry_id));
    }
    let total = base_score.clamp(1, i64::MAX as u64 / 10_000) * 10_000;
    Ok(total as i64)
}

/// A scored entry, identified by its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scored {
    pub id: Uuid,
    pub base_score: u64,
    pub total_score: i64,
}

/// Indices (in id order) of the winning entries, best first. When nobody
/// scored, every entry wins: that is the "refund all" outcome.
pub fn winning_indices(entries: &[Scored], places: usize) -> Vec<usize> {
    let ordered: Vec<Scored> = entries
        .iter()
        .copied()
        .sorted_by_key(|entry| entry.id)
        .collect();
    if ordered.iter().all(|entry| entry.base_score == 0) {
        return (0..ordered.len()).collect();
    }
    (0..ordered.len())
        .sorted_by_key(|&index| (Reverse(ordered[index].base_score), ordered[index].id))
        .take(places)
        .collect()
}

/// Number of announced outcomes: every ordered choice of `places` winners
/// from `entries`, plus the refund-all outcome. `None` on overflow.
pub fn outcome_count(entries: usize, places: usize) -> Option<usize> {
    if places > entries {
        return Some(1);
    }
    (entries - places + 1..=entries)
        .try_fold(1usize, |count, factor| count.checked_mul(factor))?
        .checked_add(1)
}

/// Every announced outcome, in the order the coordinator also generates.
pub fn ranking_outcomes(entries: usize, places: usize) -> Vec<Vec<usize>> {
    let mut outcomes: Vec<Vec<usize>> = (0..entries).permutations(places).collect();
    outcomes.push((0..entries).collect());
    outcomes
}

/// The attested message for an outcome: each winner index as a big-endian
/// `u64`. Fixed width so the message does not depend on the platform.
pub fn outcome_message(winners: &[usize]) -> Vec<u8> {
    winners
        .iter()
        .flat_map(|&index| (index as u64).to_be_bytes())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::{NoContext, Timestamp};

    fn reading(baseline: f64, observed: f64) -> Reading {
        Reading {
            target: "KORD".into(),
            metric: "m".into(),
            baseline: Some(baseline),
            observed: Some(observed),
        }
    }

    fn entry_id(millis: u64) -> Uuid {
        Uuid::new_v7(Timestamp::from_unix(
            NoContext,
            millis / 1000,
            (millis % 1000) as u32 * 1_000_000,
        ))
    }

    #[test]
    fn adjusted_showdown_compares_surviving_weight_exactly() {
        let ordinary_void = adjusted_showdown_rank(675, 8, true);
        let captain_void = adjusted_showdown_rank(600, 8, false);
        assert_eq!(ordinary_void, captain_void);
        assert!(adjusted_showdown_rank(601, 8, false) > ordinary_void);
        assert_eq!(adjusted_showdown_rank(0, 6, false), Some(0));
        assert_eq!(adjusted_showdown_rank(900, 5, true), Some(378_000));
        assert_eq!(adjusted_showdown_rank(450, 3, false), Some(378_000));
        assert_eq!(adjusted_showdown_rank(451, 3, false), None);
        assert_eq!(adjusted_showdown_rank(0, 2, true), None);
        assert_eq!(adjusted_showdown_rank(901, 6, false), None);
    }

    #[test]
    fn predictions_score_against_the_baseline_by_par_rule() {
        use ValueOptions::{Over, Par, Under};
        assert_eq!(
            points(&Par, ParRule::Exact, &reading(70.0, 70.0)),
            PAR_POINTS
        );
        assert_eq!(points(&Par, ParRule::Exact, &reading(70.0, 71.0)), 0);
        assert_eq!(
            points(&Over, ParRule::Exact, &reading(70.0, 71.0)),
            OVER_OR_UNDER_POINTS
        );
        assert_eq!(points(&Over, ParRule::Exact, &reading(70.0, 69.0)), 0);
        assert_eq!(
            points(&Under, ParRule::Exact, &reading(70.0, 69.0)),
            OVER_OR_UNDER_POINTS
        );
        assert_eq!(
            points(&Par, ParRule::Rounded, &reading(70.0, 70.4)),
            PAR_POINTS
        );
        assert_eq!(points(&Over, ParRule::Rounded, &reading(70.0, 70.4)), 0);
        assert_eq!(
            points(&Par, ParRule::Within(0.1), &reading(0.3, 0.35)),
            PAR_POINTS
        );
        assert_eq!(points(&Par, ParRule::Within(0.1), &reading(0.3, 0.5)), 0);
        assert_eq!(
            points(&Par, ParRule::Compass(22.0), &reading(350.0, 10.0)),
            PAR_POINTS
        );
        assert_eq!(
            points(&Par, ParRule::Compass(22.0), &reading(300.0, 10.0)),
            0
        );
        let missing = Reading {
            observed: None,
            ..reading(1.0, 1.0)
        };
        assert_eq!(points(&Par, ParRule::Exact, &missing), 0);
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for prediction in [Over, Par, Under] {
                assert_eq!(
                    points(&prediction, ParRule::Exact, &reading(70.0, invalid)),
                    0
                );
                assert_eq!(
                    points(&prediction, ParRule::Exact, &reading(invalid, 70.0)),
                    0
                );
            }
        }
    }

    #[test]
    fn only_enabled_metrics_score() {
        let picks = vec![
            Pick {
                target: "KORD".into(),
                metric: "m".into(),
                prediction: ValueOptions::Par,
                captain: false,
            },
            Pick {
                target: "KORD".into(),
                metric: "other".into(),
                prediction: ValueOptions::Par,
                captain: false,
            },
        ];
        let rule = |_: &str, _: &str| Some(PickRule::Fixed(ParRule::Exact));
        let readings = vec![reading(1.0, 1.0)];
        assert_eq!(
            base_score(&picks, &readings, &["m".into()], rule),
            PAR_POINTS
        );
        assert_eq!(base_score(&picks, &readings, &["other".into()], rule), 0);
        assert_eq!(
            base_score(&picks, &readings, &["m".into()], |_, _| None),
            0,
            "a pick without a rule earns nothing"
        );
    }

    #[test]
    fn line_picks_have_one_right_answer_worth_ten() {
        use ValueOptions::{Over, Par, Under};
        let band = Band {
            lower: -1.5,
            upper: 0.5,
        };
        let score = |observed| {
            [Over, Par, Under]
                .map(|prediction| line_points(&prediction, band, &reading(70.0, observed)))
        };
        assert_eq!(score(68.4), [0, 0, LINE_POINTS], "a miss of -1.6 is Under");
        assert_eq!(score(68.5), [0, LINE_POINTS, 0], "the lower cut is Par");
        assert_eq!(score(70.0), [0, LINE_POINTS, 0]);
        assert_eq!(score(70.5), [0, LINE_POINTS, 0], "the upper cut is Par");
        assert_eq!(score(70.6), [LINE_POINTS, 0, 0]);
        for invalid in [f64::NAN, f64::INFINITY] {
            assert_eq!(score(invalid), [0, 0, 0]);
        }
        let missing = Reading {
            baseline: None,
            ..reading(70.0, 70.0)
        };
        assert_eq!(line_points(&Par, band, &missing), 0);
        assert_eq!(
            pick_points(&Par, PickRule::Line(band), &reading(70.0, 70.0), false),
            LINE_POINTS
        );
        assert_eq!(
            pick_points(
                &Par,
                PickRule::Fixed(ParRule::Exact),
                &reading(70.0, 70.0),
                false
            ),
            PAR_POINTS
        );
    }

    #[test]
    fn showdown_picks_score_granular_tenths_and_double_captain() {
        use ValueOptions::{Over, Par, Under};
        // Band [-1.0, 1.0]: mid = 0.0, half = 1.0, cap_reach = 4.0.
        let band = Band {
            lower: -1.0,
            upper: 1.0,
        };
        // Dead-center Par: 100 + 50 = 150 (15.0 pts), 300 as Captain.
        assert_eq!(
            showdown_points(&Par, band, &reading(70.0, 70.0), false),
            150
        );
        assert_eq!(showdown_points(&Par, band, &reading(70.0, 70.0), true), 300);
        // Par boundary: 100 + 0 = 100 (10.0 pts), 200 as Captain.
        assert_eq!(
            showdown_points(&Par, band, &reading(70.0, 71.0), false),
            100
        );
        assert_eq!(showdown_points(&Par, band, &reading(70.0, 69.0), true), 200);
        // Par halfway from center to edge (miss = 0.5): 100 + 25 = 125.
        assert_eq!(
            showdown_points(&Par, band, &reading(70.0, 70.5), false),
            125
        );
        // Over by 2 half-bands (miss = 3.0 -> 2.0 past upper 1.0): 100 + 25 = 125.
        assert_eq!(
            showdown_points(&Over, band, &reading(70.0, 73.0), false),
            125
        );
        assert_eq!(
            showdown_points(&Over, band, &reading(70.0, 73.0), true),
            250
        );
        // Over capped at 4 half-bands (miss = 5.0 -> 4.0 past upper 1.0): 150.
        assert_eq!(
            showdown_points(&Over, band, &reading(70.0, 75.0), false),
            150
        );
        assert_eq!(
            showdown_points(&Over, band, &reading(70.0, 90.0), false),
            150
        );
        // Under by 1 half-band (miss = -2.0 -> 1.0 below lower -1.0): 100 + 12.5 -> 113.
        assert_eq!(
            showdown_points(&Under, band, &reading(70.0, 68.0), false),
            113
        );
        // Wrong side or missing/non-finite earns 0 even as Captain.
        assert_eq!(showdown_points(&Over, band, &reading(70.0, 70.0), true), 0);
        assert_eq!(
            showdown_points(&Over, band, &reading(70.0, f64::NAN), true),
            0
        );
        assert_eq!(showdown_settled_cuts(band), (-5.0, 5.0));
        // Past the settled cuts, any further extreme still scores the cap (150).
        let (lo, hi) = showdown_settled_cuts(band);
        assert_eq!(
            showdown_points(&Over, band, &reading(70.0, 70.0 + hi + 0.1), false),
            150
        );
        assert_eq!(
            showdown_points(&Under, band, &reading(70.0, 70.0 + lo - 0.1), false),
            150
        );
        assert_eq!(ScoringRules::Showdown.format_points(634), "63.4");
        assert_eq!(ScoringRules::Lines.format_points(50), "50");
    }

    #[test]
    fn scoring_rules_have_a_stable_encoding() {
        assert_eq!(
            serde_json::to_string(&ScoringRules::Showdown).unwrap(),
            r#""showdown""#
        );
        assert_eq!(
            serde_json::to_string(&ScoringRules::Lines).unwrap(),
            r#""lines""#
        );
        assert_eq!(
            serde_json::to_string(&ScoringRules::Fixed).unwrap(),
            r#""fixed""#
        );
        assert_eq!(ScoringRules::default(), ScoringRules::Fixed);
        assert!(!ScoringRules::Fixed.uses_lines());
        assert!(ScoringRules::Lines.uses_lines());
        assert!(ScoringRules::Showdown.uses_lines());
        for rules in [
            ScoringRules::Fixed,
            ScoringRules::Lines,
            ScoringRules::Showdown,
        ] {
            assert_eq!(ScoringRules::from_storage(rules.as_str()), Some(rules));
        }
    }

    #[test]
    fn equal_points_have_equal_stored_scores_and_zero_stays_positive() {
        let earlier = entry_id(1_000_001);
        let later = entry_id(1_000_002);
        assert_eq!(
            total_score(earlier, 20).unwrap(),
            total_score(later, 20).unwrap()
        );
        assert_eq!(total_score(earlier, 20).unwrap(), 200_000);
        assert!(total_score(earlier, 0).unwrap() > 0);
        assert!(total_score(later, 20).unwrap() > total_score(earlier, 10).unwrap());
        assert!(total_score(Uuid::from_u128(0x1234), 20).is_err());
    }

    #[test]
    fn earlier_entries_win_ties_across_timestamp_boundaries() {
        let scored = |millis| {
            let id = entry_id(millis);
            Scored {
                id,
                base_score: 20,
                total_score: total_score(id, 20).unwrap(),
            }
        };
        for (earlier, later) in [(9_999, 10_000), (86_399_999, 86_400_000)] {
            let first = scored(earlier);
            let second = scored(later);
            assert_eq!(first.total_score, second.total_score);
            assert_eq!(winning_indices(&[second, first], 1), vec![0]);
        }
    }

    #[test]
    fn ranking_uses_full_id_for_same_millisecond_ties_and_ignores_legacy_penalties() {
        let earlier_id = entry_id(9_999);
        let later_id = entry_id(10_000);
        let earlier = Scored {
            id: earlier_id,
            base_score: 20,
            total_score: 190_001,
        };
        let later = Scored {
            id: later_id,
            base_score: 20,
            total_score: 200_000,
        };
        assert_eq!(winning_indices(&[later, earlier], 1), vec![0]);

        let low_id = Uuid::from_u128(earlier_id.as_u128() & !0xffff);
        let high_id = Uuid::from_u128(low_id.as_u128() + 1);
        let same_time = [
            Scored {
                id: high_id,
                ..earlier
            },
            Scored {
                id: low_id,
                ..earlier
            },
        ];
        assert_eq!(winning_indices(&same_time, 1), vec![0]);
    }

    #[test]
    fn winners_follow_score_order_by_stable_entry_index() {
        let scored = |millis, base| Scored {
            id: entry_id(millis),
            base_score: base,
            total_score: total_score(entry_id(millis), base).unwrap(),
        };
        let (a, b, c) = (scored(1, 0), scored(2, 30), scored(3, 20));
        assert_eq!(winning_indices(&[c, a, b], 2), vec![1, 2]);
        assert_eq!(winning_indices(&[c, a, b], 5), vec![1, 2, 0]);
        assert_eq!(
            winning_indices(&[scored(1, 0), scored(2, 0)], 1),
            vec![0, 1]
        );
        assert!(winning_indices(&[], 1).is_empty());
    }

    #[test]
    fn outcome_encoding_is_stable() {
        let mut expected = 1u64.to_be_bytes().to_vec();
        expected.extend(2u64.to_be_bytes());
        assert_eq!(outcome_message(&[1, 2]), expected);
        assert_eq!(ranking_outcomes(3, 2).len(), 7);
        assert_eq!(ranking_outcomes(3, 2)[0], vec![0, 1]);
        assert_eq!(ranking_outcomes(3, 2)[6], vec![0, 1, 2]);
        assert_eq!(outcome_count(3, 2), Some(7));
        assert_eq!(outcome_count(25, 3), Some(13_801));
        assert_eq!(outcome_count(25, 5), Some(6_375_601));
        assert_eq!(outcome_count(usize::MAX, 3), None);
        for (entries, places) in [(5, 3), (20, 3), (10, 1)] {
            assert_eq!(
                ranking_outcomes(entries, places).len(),
                outcome_count(entries, places).unwrap()
            );
        }
    }

    #[test]
    fn pick_captain_serialization_compass_par_and_asymmetric_showdown_bullseye() {
        // Pick.captain omits false on wire and preserves true.
        let normal = Pick {
            target: "KDEN".into(),
            metric: "temp_high".into(),
            prediction: ValueOptions::Par,
            captain: false,
        };
        let captain = Pick {
            captain: true,
            ..normal.clone()
        };
        let normal_json = serde_json::to_string(&normal).unwrap();
        let captain_json = serde_json::to_string(&captain).unwrap();
        assert!(!normal_json.contains("captain"));
        assert!(captain_json.contains("\"captain\":true"));

        // Compass Par compares angular difference (observed - baseline), not their sum.
        assert_eq!(
            points(
                &ValueOptions::Par,
                ParRule::Compass(15.0),
                &reading(90.0, 90.0)
            ),
            PAR_POINTS
        );

        // Asymmetric band tests midpoint (lower + upper) / 2 and half-width scaling on Par.
        let band = Band {
            lower: 2.0,
            upper: 6.0,
        };
        // Exact midpoint miss = 4.0 -> closeness 1.0 -> 150 tenths.
        assert_eq!(
            showdown_points(&ValueOptions::Par, band, &reading(10.0, 14.0), false),
            150
        );
        // Halfway between midpoint (4.0) and upper cut (6.0), miss = 5.0 -> closeness 0.5 -> 125 tenths.
        assert_eq!(
            showdown_points(&ValueOptions::Par, band, &reading(10.0, 15.0), false),
            125
        );
        // Over/Under divide margin past cut by half-width (2.0), not multiply:
        // miss = 8.0 -> (8 - 6) / 2 * 12.5 = 12.5 -> 113 tenths (vs * 2 -> 150).
        assert_eq!(
            showdown_points(&ValueOptions::Over, band, &reading(10.0, 18.0), false),
            113
        );
        // miss = 0.0 -> (2 - 0) / 2 * 12.5 = 12.5 -> 113 tenths (vs * 2 -> 150).
        assert_eq!(
            showdown_points(&ValueOptions::Under, band, &reading(10.0, 10.0), false),
            113
        );
        // Non-finite baseline or observed individually yields 0 (kills || -> &&).
        assert_eq!(
            showdown_points(&ValueOptions::Par, band, &reading(f64::NAN, 14.0), false),
            0
        );
        assert_eq!(
            showdown_points(&ValueOptions::Par, band, &reading(10.0, f64::NAN), false),
            0
        );
    }

    #[test]
    fn streak_avoid_tail_scores_margin_and_handles_boundaries() {
        let band = Band {
            lower: -1.0,
            upper: 1.0,
        };
        // NotUnder wins on miss >= -1.0 (Par or Over), loses below -1.0.
        assert_eq!(
            streak_pick_result(
                StreakPrediction::NotUnder,
                StreakPickMode::AvoidTail,
                band,
                &reading(70.0, 69.0)
            ),
            Some((true, 0))
        );
        assert_eq!(
            streak_pick_result(
                StreakPrediction::NotUnder,
                StreakPickMode::AvoidTail,
                band,
                &reading(70.0, 71.0)
            ),
            Some((true, 25))
        );
        assert_eq!(
            streak_pick_result(
                StreakPrediction::NotUnder,
                StreakPickMode::AvoidTail,
                band,
                &reading(70.0, 75.0)
            ),
            Some((true, 50))
        );
        assert_eq!(
            streak_pick_result(
                StreakPrediction::NotUnder,
                StreakPickMode::AvoidTail,
                band,
                &reading(70.0, 68.9)
            ),
            Some((false, 0))
        );

        // NotOver wins on miss <= 1.0 (Par or Under), loses above 1.0.
        assert_eq!(
            streak_pick_result(
                StreakPrediction::NotOver,
                StreakPickMode::AvoidTail,
                band,
                &reading(70.0, 71.0)
            ),
            Some((true, 0))
        );
        assert_eq!(
            streak_pick_result(
                StreakPrediction::NotOver,
                StreakPickMode::AvoidTail,
                band,
                &reading(70.0, 69.0)
            ),
            Some((true, 25))
        );
        assert_eq!(
            streak_pick_result(
                StreakPrediction::NotOver,
                StreakPickMode::AvoidTail,
                band,
                &reading(70.0, 66.0)
            ),
            Some((true, 50))
        );
        assert_eq!(
            streak_pick_result(
                StreakPrediction::NotOver,
                StreakPickMode::AvoidTail,
                band,
                &reading(70.0, 71.1)
            ),
            Some((false, 0))
        );

        // Missing or non-finite returns None.
        assert_eq!(
            streak_pick_result(
                StreakPrediction::NotUnder,
                StreakPickMode::AvoidTail,
                band,
                &reading(70.0, f64::NAN)
            ),
            None
        );

        // Settled cuts lock max margin past 4 half-bands.
        let (lo, hi) = streak_settled_cuts(band);
        assert_eq!((lo, hi), (-3.0, 3.0));
        assert_eq!(
            streak_pick_result(
                StreakPrediction::NotOver,
                StreakPickMode::AvoidTail,
                band,
                &reading(70.0, 70.0 + lo)
            ),
            Some((true, 50))
        );
        assert_eq!(
            streak_pick_result(
                StreakPrediction::NotUnder,
                StreakPickMode::AvoidTail,
                band,
                &reading(70.0, 70.0 + hi)
            ),
            Some((true, 50))
        );
    }

    #[test]
    fn streak_modes_handle_elimination_mulligan_reset_push_and_missed_picks() {
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();

        // 1-Strike Survivor: Win, Push, Loss, MissedPick.
        let mut s1 = StreakStanding::initial(a);
        apply_streak_round(&mut s1, 1, 1, Some((StreakPickOutcome::Win, 30)));
        assert!(s1.alive && s1.current_streak == 1 && s1.best_streak == 1 && s1.best_margin == 30);
        apply_streak_round(&mut s1, 2, 1, Some((StreakPickOutcome::Push, 0)));
        assert!(s1.alive && s1.current_streak == 1 && s1.strikes == 0);
        apply_streak_round(&mut s1, 3, 1, Some((StreakPickOutcome::Loss, 0)));
        assert!(!s1.alive);
        assert_eq!(s1.eliminated_round, Some(3));
        assert_eq!(s1.elimination_reason, Some(StreakEliminationReason::Loss));
        assert_eq!(s1.best_streak, 1);
        assert_eq!(s1.best_margin, 30);

        // 2-Strike Mulligan: 1st loss absorbs a strike, 2nd loss eliminates.
        let mut s2 = StreakStanding::initial(b);
        apply_streak_round(&mut s2, 1, 2, Some((StreakPickOutcome::Win, 20)));
        apply_streak_round(&mut s2, 2, 2, Some((StreakPickOutcome::Loss, 0)));
        assert!(s2.alive && s2.strikes == 1 && s2.best_streak == 1);
        apply_streak_round(&mut s2, 3, 2, Some((StreakPickOutcome::Win, 40)));
        assert!(s2.alive && s2.best_streak == 2 && s2.best_margin == 60);
        apply_streak_round(&mut s2, 4, 2, Some((StreakPickOutcome::Loss, 0)));
        assert!(!s2.alive && s2.strikes == 2 && s2.eliminated_round == Some(4));

        // ESPN Reset (strikes_allowed = 0): loss resets current_streak, preserves best_streak;
        // missed pick eliminates.
        let mut s3 = StreakStanding::initial(a);
        apply_streak_round(&mut s3, 1, 0, Some((StreakPickOutcome::Win, 25)));
        apply_streak_round(&mut s3, 2, 0, Some((StreakPickOutcome::Win, 15)));
        assert_eq!((s3.best_streak, s3.best_margin), (2, 40));
        apply_streak_round(&mut s3, 3, 0, Some((StreakPickOutcome::Loss, 0)));
        assert!(s3.alive && s3.current_streak == 0 && s3.best_streak == 2 && s3.best_margin == 40);
        apply_streak_round(&mut s3, 4, 0, None);
        assert!(!s3.alive);
        assert_eq!(
            s3.elimination_reason,
            Some(StreakEliminationReason::MissedPick)
        );
        assert_eq!((s3.best_streak, s3.best_margin), (2, 40));

        // Base score packing & early completion.
        let mut winner = StreakStanding::initial(a);
        let mut loser = StreakStanding::initial(b);
        apply_streak_round(&mut winner, 1, 1, Some((StreakPickOutcome::Win, 10)));
        apply_streak_round(&mut loser, 1, 1, Some((StreakPickOutcome::Loss, 0)));
        assert!(streak_season_complete(
            &[winner.clone(), loser.clone()],
            1,
            12,
            1
        ));
        assert!(streak_base_score(&winner, 1, 1) > streak_base_score(&loser, 1, 1));
        assert_eq!(streak_base_score(&loser, 1, 1), 0);
        assert_eq!(
            ScoringRules::Streak.format_points(streak_base_score(&winner, 1, 1)),
            "1w (+1.0)"
        );
    }

    #[test]
    fn total_score_preserves_large_base_scores_without_premature_clamping() {
        // i64::MAX as u64 % 10_000 == 5_807; a base_score above that must not clamp to 5_807.
        assert_eq!(total_score(entry_id(1_000), 10_000).unwrap(), 100_000_000);
    }

    #[test]
    fn categorical_precip_phase_option_a_scoring() {
        // Option A: 10 pts when agreeing with NOAA forecast, 20 pts on phase upset, 0 otherwise.
        let rain_as_forecast = reading(1.0, 1.0); // baseline=Rain, observed=Rain
        assert_eq!(
            points(&ValueOptions::Rain, ParRule::Categorical, &rain_as_forecast),
            OVER_OR_UNDER_POINTS
        );
        assert_eq!(
            points(&ValueOptions::Mix, ParRule::Categorical, &rain_as_forecast),
            0
        );
        assert_eq!(
            points(&ValueOptions::Par, ParRule::Categorical, &rain_as_forecast),
            0
        );

        // Phase upset: NOAA forecast Rain (1.0), observed Snow (3.0) -> 20 pts.
        let upset_snow = reading(1.0, 3.0);
        assert_eq!(
            points(&ValueOptions::Snow, ParRule::Categorical, &upset_snow),
            PAR_POINTS
        );
        assert_eq!(
            points(&ValueOptions::Rain, ParRule::Categorical, &upset_snow),
            0
        );

        // Missing/non-finite readings earn 0.
        assert_eq!(
            points(
                &ValueOptions::Dry,
                ParRule::Categorical,
                &reading(f64::NAN, 0.0)
            ),
            0
        );
        assert_eq!(
            points(&ValueOptions::Dry, ParRule::Within(0.1), &reading(0.0, 0.0)),
            0
        );
    }

    #[test]
    fn categorical_precip_phase_lines_and_showdown_scoring() {
        let rain_as_forecast = reading(1.0, 1.0); // baseline=Rain, observed=Rain
        let upset_snow = reading(1.0, 3.0); // baseline=Rain, observed=Snow

        // Lines rules: exact phase match earns LINE_POINTS (10), wrong earns 0.
        assert_eq!(
            pick_points(
                &ValueOptions::Rain,
                PickRule::CategoricalLine,
                &rain_as_forecast,
                false
            ),
            LINE_POINTS
        );
        assert_eq!(
            pick_points(
                &ValueOptions::Snow,
                PickRule::CategoricalLine,
                &upset_snow,
                false
            ),
            LINE_POINTS
        );
        assert_eq!(
            pick_points(
                &ValueOptions::Rain,
                PickRule::CategoricalLine,
                &upset_snow,
                false
            ),
            0
        );
        assert_eq!(
            pick_points(
                &ValueOptions::Par,
                PickRule::CategoricalLine,
                &rain_as_forecast,
                false
            ),
            0
        );

        // Showdown rules: 100 tenths on forecast match, 150 tenths on phase upset, 2x Captain.
        assert_eq!(
            pick_points(
                &ValueOptions::Rain,
                PickRule::CategoricalShowdown,
                &rain_as_forecast,
                false
            ),
            SHOWDOWN_BASE_TENTHS
        );
        assert_eq!(
            pick_points(
                &ValueOptions::Rain,
                PickRule::CategoricalShowdown,
                &rain_as_forecast,
                true
            ),
            SHOWDOWN_BASE_TENTHS * SHOWDOWN_CAPTAIN_MULTIPLIER
        );
        assert_eq!(
            pick_points(
                &ValueOptions::Snow,
                PickRule::CategoricalShowdown,
                &upset_snow,
                false
            ),
            SHOWDOWN_BASE_TENTHS + SHOWDOWN_MAX_BONUS_TENTHS
        );
        assert_eq!(
            pick_points(
                &ValueOptions::Snow,
                PickRule::CategoricalShowdown,
                &upset_snow,
                true
            ),
            (SHOWDOWN_BASE_TENTHS + SHOWDOWN_MAX_BONUS_TENTHS) * SHOWDOWN_CAPTAIN_MULTIPLIER
        );
        assert_eq!(
            pick_points(
                &ValueOptions::Dry,
                PickRule::CategoricalShowdown,
                &upset_snow,
                true
            ),
            0
        );
        assert_eq!(
            pick_points(
                &ValueOptions::Dry,
                PickRule::CategoricalShowdown,
                &reading(f64::NAN, 0.0),
                false
            ),
            0
        );
    }
}
