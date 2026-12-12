//! Property-based tests for `oracle` scoring, line fitting, calendar DST,
//! parquet filename validation, and statement/attestation cryptography.

use std::collections::BTreeSet;

use oracle::calendar::Calendar;
use oracle::events::ValueOptions;
use oracle::file_access::{FileKind, ParquetFileName};
use oracle::lines::{self, Band};
use oracle::scoring::{
    self, LINE_POINTS, OVER_OR_UNDER_POINTS, PAR_POINTS, SHOWDOWN_BASE_TENTHS,
    SHOWDOWN_CAPTAIN_MULTIPLIER, SHOWDOWN_MAX_BONUS_TENTHS, Scored,
};
use oracle::signing::SigningKey;
use oracle::sources::{ParRule, Reading};
use oracle::statement::{LineTerms, ObservationTerms, Outcomes, RankingOutcomes, Statement, Terms};
use proptest::prelude::*;
use time::{Date, Month, OffsetDateTime};
use uuid::{NoContext, Timestamp, Uuid};

fn reading(baseline: Option<f64>, observed: Option<f64>) -> Reading {
    Reading {
        target: "KDEN".to_string(),
        metric: "temp_high".to_string(),
        baseline,
        observed,
    }
}

fn finite_val() -> impl Strategy<Value = f64> {
    -200.0f64..=200.0f64
}

fn band_strategy() -> impl Strategy<Value = Band> {
    (-50.0f64..=50.0f64, 0.0f64..=50.0f64).prop_map(|(lower, width)| Band {
        lower,
        upper: lower + width,
    })
}

fn uuidv7_at(ms: u64, seq: u16) -> Uuid {
    let ts = Timestamp::from_unix(NoContext, ms / 1000, ((ms % 1000) * 1_000_000) as u32);
    let mut bytes = *Uuid::new_v7(ts).as_bytes();
    // Deterministic low bits so shrinking stays reproducible.
    bytes[14] = (seq >> 8) as u8;
    bytes[15] = (seq & 0xff) as u8;
    Uuid::from_bytes(bytes)
}

fn calendar_strategy() -> impl Strategy<Value = Calendar> {
    prop_oneof![
        Just(Calendar::Utc),
        Just(Calendar::from_zone_name("America/New_York").unwrap()),
        Just(Calendar::from_zone_name("America/Los_Angeles").unwrap()),
        Just(Calendar::from_zone_name("Europe/London").unwrap()),
        Just(Calendar::from_zone_name("Australia/Lord_Howe").unwrap()),
        Just(Calendar::from_zone_name("America/Sao_Paulo").unwrap()),
    ]
}

fn date_strategy() -> impl Strategy<Value = Date> {
    (2024i32..=2028, 1u8..=12, 1u8..=28)
        .prop_map(|(y, m, d)| Date::from_calendar_date(y, Month::try_from(m).unwrap(), d).unwrap())
}

proptest! {
    // -------------------------------------------------------------------------
    // Scoring invariants
    // -------------------------------------------------------------------------

    #[test]
    fn fixed_exact_and_rounded_partition_predictions(
        baseline in finite_val(),
        observed in finite_val(),
        rounded in any::<bool>(),
    ) {
        let rule = if rounded { ParRule::Rounded } else { ParRule::Exact };
        let r = reading(Some(baseline), Some(observed));
        let p_over = scoring::points(&ValueOptions::Over, rule, &r);
        let p_par = scoring::points(&ValueOptions::Par, rule, &r);
        let p_under = scoring::points(&ValueOptions::Under, rule, &r);

        let nonzero = [p_over, p_par, p_under].into_iter().filter(|&p| p > 0).count();
        prop_assert_eq!(nonzero, 1, "exactly one prediction must score for Exact/Rounded");
        prop_assert!(p_over == 0 || p_over == OVER_OR_UNDER_POINTS);
        prop_assert!(p_under == 0 || p_under == OVER_OR_UNDER_POINTS);
        prop_assert!(p_par == 0 || p_par == PAR_POINTS);
    }

    #[test]
    fn fixed_points_zero_when_missing_or_non_finite(
        val in finite_val(),
        non_finite in prop_oneof![Just(f64::NAN), Just(f64::INFINITY), Just(f64::NEG_INFINITY)],
    ) {
        let cases = [
            reading(None, Some(val)),
            reading(Some(val), None),
            reading(None, None),
            reading(Some(non_finite), Some(val)),
            reading(Some(val), Some(non_finite)),
        ];
        for r in &cases {
            for pred in [ValueOptions::Over, ValueOptions::Par, ValueOptions::Under] {
                prop_assert_eq!(scoring::points(&pred, ParRule::Exact, r), 0);
                prop_assert_eq!(scoring::points(&pred, ParRule::Within(5.0), r), 0);
                prop_assert_eq!(
                    scoring::line_points(&pred, Band { lower: -1.0, upper: 1.0 }, r),
                    0
                );
                prop_assert_eq!(
                    scoring::showdown_points(&pred, Band { lower: -1.0, upper: 1.0 }, r, true),
                    0
                );
            }
        }
    }

    #[test]
    fn compass_par_is_360_degree_periodic(
        baseline in 0.0f64..360.0f64,
        observed in 0.0f64..360.0f64,
        tolerance in 0.0f64..=180.0f64,
        turns in -3i32..=3i32,
    ) {
        // Avoid floating-point boundary epsilon right on tolerance.
        let diff = (observed - baseline).abs() % 360.0;
        let angular = diff.min(360.0 - diff);
        prop_assume!((angular - tolerance).abs() > 1e-6);

        let shifted = observed + f64::from(turns) * 360.0;
        let p1 = scoring::points(&ValueOptions::Par, ParRule::Compass(tolerance), &reading(Some(baseline), Some(observed)));
        let p2 = scoring::points(&ValueOptions::Par, ParRule::Compass(tolerance), &reading(Some(baseline), Some(shifted)));
        prop_assert_eq!(p1, p2);
    }

    #[test]
    fn line_points_exact_partition(
        baseline in finite_val(),
        observed in finite_val(),
        band in band_strategy(),
    ) {
        let r = reading(Some(baseline), Some(observed));
        let scores = [
            scoring::line_points(&ValueOptions::Under, band, &r),
            scoring::line_points(&ValueOptions::Par, band, &r),
            scoring::line_points(&ValueOptions::Over, band, &r),
        ];
        let total: u64 = scores.iter().sum();
        prop_assert_eq!(total, LINE_POINTS);
        prop_assert_eq!(scores.iter().filter(|&&s| s == LINE_POINTS).count(), 1);
    }

    #[test]
    fn showdown_points_partition_bounds_captain_and_monotonicity(
        baseline in -100.0f64..=100.0f64,
        miss in -100.0f64..=100.0f64,
        delta in 0.0f64..=50.0f64,
        band in band_strategy(),
        captain in any::<bool>(),
    ) {
        let r = reading(Some(baseline), Some(baseline + miss));
        let preds = [ValueOptions::Under, ValueOptions::Par, ValueOptions::Over];
        let scores: Vec<u64> = preds
            .iter()
            .map(|p| scoring::showdown_points(p, band, &r, captain))
            .collect();
        let non_captain: Vec<u64> = preds
            .iter()
            .map(|p| scoring::showdown_points(p, band, &r, false))
            .collect();

        // Exact partition: only 1 prediction scores.
        let winners: Vec<u64> = scores.iter().copied().filter(|&s| s > 0).collect();
        prop_assert_eq!(winners.len(), 1);

        let mult = if captain { SHOWDOWN_CAPTAIN_MULTIPLIER } else { 1 };
        let min_pts = SHOWDOWN_BASE_TENTHS * mult;
        let max_pts = (SHOWDOWN_BASE_TENTHS + SHOWDOWN_MAX_BONUS_TENTHS) * mult;
        prop_assert!((min_pts..=max_pts).contains(&winners[0]));

        // Captain is exact 2x.
        for (c, nc) in scores.iter().zip(non_captain.iter()) {
            prop_assert_eq!(*c, if captain { nc * SHOWDOWN_CAPTAIN_MULTIPLIER } else { *nc });
        }

        // Monotonicity on Over past band.upper.
        let over_a = band.upper + delta + 1e-6;
        let over_b = over_a + delta;
        let sa = scoring::showdown_points(
            &ValueOptions::Over,
            band,
            &reading(Some(baseline), Some(baseline + over_a)),
            captain,
        );
        let sb = scoring::showdown_points(
            &ValueOptions::Over,
            band,
            &reading(Some(baseline), Some(baseline + over_b)),
            captain,
        );
        prop_assert!(sb >= sa);

        // Monotonicity on Under below band.lower.
        let under_a = band.lower - delta - 1e-6;
        let under_b = under_a - delta;
        let ua = scoring::showdown_points(
            &ValueOptions::Under,
            band,
            &reading(Some(baseline), Some(baseline + under_a)),
            captain,
        );
        let ub = scoring::showdown_points(
            &ValueOptions::Under,
            band,
            &reading(Some(baseline), Some(baseline + under_b)),
            captain,
        );
        prop_assert!(ub >= ua);

        // Settled cuts lock in the max bonus.
        let (low_cut, high_cut) = scoring::showdown_settled_cuts(band);
        let locked_over = scoring::showdown_points(
            &ValueOptions::Over,
            band,
            &reading(Some(baseline), Some(baseline + high_cut + 1e-4)),
            captain,
        );
        let locked_under = scoring::showdown_points(
            &ValueOptions::Under,
            band,
            &reading(Some(baseline), Some(baseline + low_cut - 1e-4)),
            captain,
        );
        prop_assert_eq!(locked_over, max_pts);
        prop_assert_eq!(locked_under, max_pts);
    }

    #[test]
    fn winning_indices_permutation_invariant_and_in_ranking_outcomes(
        scores in prop::collection::vec(0u64..=500u64, 1..=6),
        places in 1usize..=3usize,
        rotate in 0usize..6usize,
    ) {
        let n = scores.len();
        let places = places.min(n);
        let entries: Vec<Scored> = scores
            .iter()
            .enumerate()
            .map(|(i, &base)| {
                let id = uuidv7_at(1_760_000_000_000 + (i as u64) * 10, i as u16);
                Scored {
                    id,
                    base_score: base,
                    total_score: scoring::total_score(id, base).unwrap(),
                }
            })
            .collect();

        let mut rotated = entries.clone();
        let shift = rotate % n;
        rotated.rotate_left(shift);
        let mut reversed = entries.clone();
        reversed.reverse();

        let w_orig = scoring::winning_indices(&entries, places);
        let w_rot = scoring::winning_indices(&rotated, places);
        let w_rev = scoring::winning_indices(&reversed, places);

        prop_assert_eq!(&w_orig, &w_rot);
        prop_assert_eq!(&w_orig, &w_rev);

        let outcomes = scoring::ranking_outcomes(n, places);
        prop_assert_eq!(Some(outcomes.len()), scoring::outcome_count(n, places));
        prop_assert!(
            outcomes.contains(&w_orig),
            "winning_indices {:?} must appear in ranking_outcomes",
            w_orig
        );

        // All-zero scores must select the refund-all outcome.
        if scores.iter().all(|&s| s == 0) {
            let refund_all: Vec<usize> = (0..n).collect();
            prop_assert_eq!(w_orig, refund_all);
        } else {
            prop_assert_eq!(w_orig.len(), places);
            // Distinct winners, ordered by descending base_score then ascending index (since ids are ascending).
            let unique: BTreeSet<usize> = w_orig.iter().copied().collect();
            prop_assert_eq!(unique.len(), places);
            for pair in w_orig.windows(2) {
                let a = entries[pair[0]];
                let b = entries[pair[1]];
                prop_assert!(
                    a.base_score > b.base_score || (a.base_score == b.base_score && a.id < b.id)
                );
            }
        }
    }

    #[test]
    fn outcome_message_is_injective(
        a in prop::collection::vec(0usize..64usize, 0..8),
        b in prop::collection::vec(0usize..64usize, 0..8),
    ) {
        let ma = scoring::outcome_message(&a);
        let mb = scoring::outcome_message(&b);
        prop_assert_eq!(ma.len(), a.len() * 8);
        prop_assert_eq!(a == b, ma == mb);
    }

    #[test]
    fn total_score_monotone_and_rejects_non_v7(
        a in 0u64..=1_000_000u64,
        b in 0u64..=1_000_000u64,
        v4_bytes in any::<[u8; 16]>(),
    ) {
        let id = uuidv7_at(1_760_000_000_000, 1);
        let sa = scoring::total_score(id, a).unwrap();
        let sb = scoring::total_score(id, b).unwrap();
        prop_assert!(sa >= 10_000);
        if a <= b {
            prop_assert!(sa <= sb);
        } else {
            prop_assert!(sa >= sb);
        }

        // Force version nibble to 4 so it is never v7.
        let mut non_v7 = v4_bytes;
        non_v7[6] = (non_v7[6] & 0x0f) | 0x40;
        let bad_id = Uuid::from_bytes(non_v7);
        prop_assert!(scoring::total_score(bad_id, a).is_err());
    }

    // -------------------------------------------------------------------------
    // Line fitting invariants
    // -------------------------------------------------------------------------

    #[test]
    fn lines_fit_invariants_and_permutation_invariance(
        raw_misses in prop::collection::vec(-5000i32..=5000i32, 0..60),
        inject_nan in any::<bool>(),
    ) {
        let misses: Vec<f64> = raw_misses.into_iter().map(|v| f64::from(v) / 100.0).collect();
        let mut finite: Vec<f64> = misses.iter().copied().filter(|m| m.is_finite()).collect();
        finite.sort_by(f64::total_cmp);
        let mut distinct = finite.clone();
        distinct.dedup();

        let mut noisy = misses.clone();
        if inject_nan {
            noisy.push(f64::NAN);
            noisy.push(f64::INFINITY);
            noisy.push(f64::NEG_INFINITY);
        }
        let mut reversed = misses.clone();
        reversed.reverse();

        let fitted = lines::fit(&misses);
        prop_assert_eq!(fitted, lines::fit(&noisy));
        prop_assert_eq!(fitted, lines::fit(&reversed));

        if distinct.len() < 3 {
            prop_assert!(fitted.is_none());
        } else {
            let band = fitted.expect("3+ distinct finite misses must fit a band");
            prop_assert!(band.lower.is_finite() && band.upper.is_finite());
            prop_assert!(band.lower < band.upper);
            prop_assert!(band.lower >= distinct[0]);
            prop_assert!(band.upper <= *distinct.last().unwrap());

            // Every fitted band populates all three outcome buckets.
            let mut has_under = false;
            let mut has_par = false;
            let mut has_over = false;
            for &m in &finite {
                match band.outcome(m) {
                    ValueOptions::Under => has_under = true,
                    ValueOptions::Par => has_par = true,
                    ValueOptions::Over => has_over = true,
                }
            }
            prop_assert!(has_under && has_par && has_over);
        }
    }

    // -------------------------------------------------------------------------
    // Calendar DST & monotonicity invariants
    // -------------------------------------------------------------------------

    #[test]
    fn calendar_monotonic_and_brackets_every_instant_across_dst(
        cal in calendar_strategy(),
        ts1 in 1_704_067_200i64..=1_861_920_000i64, // 2024-01-01..2029-01-01
        delta in 0i64..=(400 * 86_400),
        date in date_strategy(),
    ) {
        let t1 = OffsetDateTime::from_unix_timestamp(ts1).unwrap();
        let t2 = OffsetDateTime::from_unix_timestamp(ts1 + delta).unwrap();

        prop_assert!(cal.date_of(t1) <= cal.date_of(t2));

        let d1 = cal.date_of(t1);
        let start = cal.start_of_day(t1);
        let next_start = cal.start_of(d1.next_day().unwrap());
        prop_assert!(start <= t1, "start_of_day ({start}) must be <= instant ({t1})");
        prop_assert!(t1 < next_start, "instant ({t1}) must be < next day start ({next_start})");

        let s_date = cal.start_of(date);
        let s_next = cal.start_of(date.next_day().unwrap());
        prop_assert!(s_date < s_next);
        prop_assert_eq!(cal.date_of(s_date), date);
    }

    // -------------------------------------------------------------------------
    // Parquet filename round-trip
    // -------------------------------------------------------------------------

    #[test]
    fn parquet_filename_display_parse_round_trip(
        is_obs in any::<bool>(),
        ts in 1_600_000_000i64..=1_900_000_000i64,
    ) {
        let kind = if is_obs { FileKind::Observations } else { FileKind::Forecasts };
        let generated_at = OffsetDateTime::from_unix_timestamp(ts).unwrap();
        let file = ParquetFileName { kind, generated_at };
        let rendered = file.to_string();
        let parsed = ParquetFileName::parse(&rendered).expect("rendered filename must parse");
        prop_assert_eq!(parsed, file);
    }

    // -------------------------------------------------------------------------
    // Statement & SigningKey determinism + tamper rejection
    // -------------------------------------------------------------------------

    #[test]
    fn statement_signing_and_attestation_invariants(
        signing_date in 1_700_000_000i64..=1_900_000_000i64,
        expiry in 1_700_000_000u32..=2_000_000_000u32,
        n_entries in 2usize..=4usize,
        winner_idx in 0usize..4usize,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let key = SigningKey::load_or_create(&tmp.path().join("oracle.pem")).unwrap();
        let event_id = uuidv7_at(1_760_000_000_000, 7);
        let nonce = key.new_event_nonce(event_id);

        let entry_ids: Vec<Uuid> = (0..n_entries)
            .map(|i| uuidv7_at(1_760_000_000_000 + (i as u64) * 100, i as u16))
            .collect();

        let statement = Statement {
            event_id,
            signing_date,
            expiry,
            nonce_point: nonce.point,
            outcomes: Outcomes::Ranking(RankingOutcomes {
                number_of_places_win: 1,
                entry_ids,
            }),
            terms: Terms::Observation(ObservationTerms {
                source: "noaa_weather".to_string(),
                start_observation_date: signing_date - 86_400,
                end_observation_date: signing_date,
                targets: vec!["KDEN".to_string()],
                scoring_fields: vec!["temp_high".to_string()],
                number_of_values_per_entry: 1,
                scoring_rules: scoring::ScoringRules::Lines,
                lines: vec![LineTerms {
                    target: "KDEN".to_string(),
                    metric: "temp_high".to_string(),
                    lower: -2.0,
                    upper: 2.0,
                    window_hours: 24,
                }],
            }),
        };

        // Determinism: signing twice produces identical BIP340 signature.
        let s1 = key.sign_statement(statement.clone());
        let s2 = key.sign_statement(statement.clone());
        prop_assert_eq!(&s1.signature, &s2.signature);
        prop_assert!(s1.verify(&key.x_only_public_key()).is_ok());

        // Tampering with expiry invalidates the signature.
        let mut tampered = s1.clone();
        tampered.statement.expiry = tampered.statement.expiry.wrapping_add(1);
        prop_assert!(tampered.verify(&key.x_only_public_key()).is_err());

        // Attestation determinism, locking-point match, and unannounced rejection.
        let messages = statement.outcome_messages();
        let announced: Vec<_> = messages
            .iter()
            .map(|m| key.locking_point(nonce.point, m))
            .collect();
        let chosen = &messages[winner_idx % messages.len()];

        let sig1 = key.attest(event_id, &nonce, &announced, chosen).unwrap();
        let sig2 = key.attest(event_id, &nonce, &announced, chosen).unwrap();
        prop_assert_eq!(sig1, sig2);
        prop_assert_eq!(sig1.base_point_mul(), key.locking_point(nonce.point, chosen));

        // Unannounced message must be rejected.
        prop_assert!(key.attest(event_id, &nonce, &announced, b"unannounced-outcome").is_err());

        // Different key must reject the nonce.
        let other_key = SigningKey::load_or_create(&tmp.path().join("other.pem")).unwrap();
        prop_assert!(other_key.attest(event_id, &nonce, &announced, chosen).is_err());
    }
}
