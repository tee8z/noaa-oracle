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

use crate::{
    events::ValueOptions,
    lines::Band,
    sources::{ParRule, Reading},
};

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
}

impl ScoringRules {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Lines => "lines",
            Self::Showdown => "showdown",
        }
    }

    pub fn from_storage(value: &str) -> Option<Self> {
        [Self::Fixed, Self::Lines, Self::Showdown]
            .into_iter()
            .find(|rules| rules.as_str() == value)
    }

    /// Whether this scoring rule freezes and scores against per-target lines.
    pub fn uses_lines(self) -> bool {
        matches!(self, Self::Lines | Self::Showdown)
    }

    /// Format a `base_score` for human display (`63.4` for Showdown, `50` otherwise).
    pub fn format_points(self, base_score: u64) -> String {
        match self {
            Self::Showdown => format!("{}.{}", base_score / 10, base_score % 10),
            Self::Fixed | Self::Lines => base_score.to_string(),
        }
    }
}

/// What one pick is scored against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PickRule {
    Fixed(ParRule),
    Line(Band),
    Showdown(Band),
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
}
