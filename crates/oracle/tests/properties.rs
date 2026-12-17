//! Property-based tests for `oracle` scoring, line fitting, calendar DST,
//! parquet filename validation, and statement/attestation cryptography.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use oracle::calendar::Calendar;
use oracle::events::ValueOptions;
use oracle::file_access::{FileKind, ParquetFileName};
use oracle::lines::{self, Band};
use oracle::request_context::{Cidr, log_value};
use oracle::scoring::{
    self, LINE_POINTS, OVER_OR_UNDER_POINTS, PAR_POINTS, SHOWDOWN_BASE_TENTHS,
    SHOWDOWN_CAPTAIN_MULTIPLIER, SHOWDOWN_MAX_BONUS_TENTHS, Scored, StreakPickMode,
    StreakPrediction,
};
use oracle::signing::SigningKey;
use oracle::sources::{ParRule, Reading};
use oracle::statement::{LineTerms, ObservationTerms, Outcomes, RankingOutcomes, Statement, Terms};
use oracle::telemetry::{parse_batch, scrub};
use proptest::prelude::*;
use serde_json::json;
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
    fn streak_avoid_tail_bounds_monotonicity_and_settled_cuts(
        baseline in -100.0f64..=100.0f64,
        miss in -100.0f64..=100.0f64,
        delta in 0.0f64..=50.0f64,
        band in band_strategy(),
    ) {
        let r = reading(Some(baseline), Some(baseline + miss));
        let (nu_won, nu_margin) = scoring::streak_pick_result(
            StreakPrediction::NotUnder,
            StreakPickMode::AvoidTail,
            band,
            &r,
        )
        .unwrap();
        let (no_won, no_margin) = scoring::streak_pick_result(
            StreakPrediction::NotOver,
            StreakPickMode::AvoidTail,
            band,
            &r,
        )
        .unwrap();

        // At least one of NotUnder / NotOver must win (both win inside Par).
        prop_assert!(nu_won || no_won);
        prop_assert!(nu_margin <= SHOWDOWN_MAX_BONUS_TENTHS);
        prop_assert!(no_margin <= SHOWDOWN_MAX_BONUS_TENTHS);
        if !nu_won {
            prop_assert_eq!(nu_margin, 0);
        }
        if !no_won {
            prop_assert_eq!(no_margin, 0);
        }

        // Monotonicity past the losing tail threshold.
        let a = band.lower + delta;
        let b = a + delta;
        let (oa, ma) = scoring::streak_pick_result(
            StreakPrediction::NotUnder,
            StreakPickMode::AvoidTail,
            band,
            &reading(Some(baseline), Some(baseline + a)),
        )
        .unwrap();
        let (ob, mb) = scoring::streak_pick_result(
            StreakPrediction::NotUnder,
            StreakPickMode::AvoidTail,
            band,
            &reading(Some(baseline), Some(baseline + b)),
        )
        .unwrap();
        prop_assert!(oa);
        prop_assert!(ob);
        prop_assert!(mb >= ma);

        // Settled cuts saturate the margin cap.
        let (low_cut, high_cut) = scoring::streak_settled_cuts(band);
        let (nu_sat_won, nu_sat_margin) = scoring::streak_pick_result(
            StreakPrediction::NotUnder,
            StreakPickMode::AvoidTail,
            band,
            &reading(Some(baseline), Some(baseline + high_cut + 1e-4)),
        )
        .unwrap();
        let (no_sat_won, no_sat_margin) = scoring::streak_pick_result(
            StreakPrediction::NotOver,
            StreakPickMode::AvoidTail,
            band,
            &reading(Some(baseline), Some(baseline + low_cut - 1e-4)),
        )
        .unwrap();
        prop_assert!(nu_sat_won);
        prop_assert_eq!(nu_sat_margin, SHOWDOWN_MAX_BONUS_TENTHS);
        prop_assert!(no_sat_won);
        prop_assert_eq!(no_sat_margin, SHOWDOWN_MAX_BONUS_TENTHS);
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
                    ValueOptions::Dry
                    | ValueOptions::Rain
                    | ValueOptions::Mix
                    | ValueOptions::Snow => unreachable!("numeric band returns Under/Par/Over"),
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

    // -------------------------------------------------------------------------
    // Cidr parsing and containment across IPv4, IPv6, and IPv4-mapped IPv6
    // -------------------------------------------------------------------------

    #[test]
    fn cidr_ipv4_prefix_and_mapped_v6_invariants(
        net_octets in any::<[u8; 4]>(),
        ip_octets in any::<[u8; 4]>(),
        prefix in 0u8..=32u8,
        bad_prefix in 33u8..=255u8,
    ) {
        let net = Ipv4Addr::from(net_octets);
        let ip = Ipv4Addr::from(ip_octets);
        let cidr = Cidr::from_str(&format!("{net}/{prefix}")).expect("valid IPv4 CIDR");

        prop_assert!(cidr.contains(IpAddr::V4(net)));
        prop_assert_eq!(
            cidr.contains(IpAddr::V4(ip)),
            cidr.contains(IpAddr::V6(ip.to_ipv6_mapped())),
            "IPv4-mapped IPv6 address must match identically to IPv4"
        );

        let expected = if prefix == 0 {
            true
        } else {
            let mask = u32::MAX << (32 - u32::from(prefix));
            (u32::from(net) & mask) == (u32::from(ip) & mask)
        };
        prop_assert_eq!(cidr.contains(IpAddr::V4(ip)), expected);

        if prefix == 0 {
            prop_assert!(cidr.contains(IpAddr::V4(ip)));
            // Non-mapped IPv6 never matches an IPv4 CIDR.
            prop_assert!(!cidr.contains(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1))));
        }
        if prefix == 32 {
            prop_assert_eq!(cidr.contains(IpAddr::V4(ip)), ip == net);
            let bare = Cidr::from_str(&net.to_string()).unwrap();
            prop_assert_eq!(bare, cidr);
        }

        let bad = format!("{net}/{bad_prefix}");
        prop_assert!(Cidr::from_str(&bad).is_err());
    }

    #[test]
    fn cidr_ipv6_prefix_invariants(
        net_segs in any::<[u16; 8]>(),
        ip_segs in any::<[u16; 8]>(),
        prefix in 0u8..=128u8,
        bad_prefix in 129u8..=255u8,
    ) {
        // Ensure pure IPv6 addresses (not ::ffff:a.b.c.d mapped IPv4).
        let mut net_segs = net_segs;
        let mut ip_segs = ip_segs;
        net_segs[0] = 0x2000 | (net_segs[0] & 0x0fff);
        ip_segs[0] = 0x2000 | (ip_segs[0] & 0x0fff);
        let net = Ipv6Addr::from(net_segs);
        let ip = Ipv6Addr::from(ip_segs);

        let cidr = Cidr::from_str(&format!("{net}/{prefix}")).expect("valid IPv6 CIDR");
        prop_assert!(cidr.contains(IpAddr::V6(net)));

        let expected = if prefix == 0 {
            true
        } else {
            let mask = u128::MAX << (128 - u32::from(prefix));
            (u128::from(net) & mask) == (u128::from(ip) & mask)
        };
        prop_assert_eq!(cidr.contains(IpAddr::V6(ip)), expected);

        if prefix == 0 {
            prop_assert!(cidr.contains(IpAddr::V6(ip)));
            prop_assert!(!cidr.contains(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        }
        if prefix == 128 {
            prop_assert_eq!(cidr.contains(IpAddr::V6(ip)), ip == net);
            let bare = Cidr::from_str(&net.to_string()).unwrap();
            prop_assert_eq!(bare, cidr);
        }

        let bad = format!("{net}/{bad_prefix}");
        prop_assert!(Cidr::from_str(&bad).is_err());
    }

    // -------------------------------------------------------------------------
    // Telemetry scrubbing, log_value sanitization, and parse_batch bounds
    // -------------------------------------------------------------------------

    #[test]
    fn telemetry_scrub_is_idempotent_and_redacts_secrets(
        input in ".*",
        prefix in "[a-zA-Z0-9 _-]{0,16}",
        suffix in "[a-zA-Z0-9 _-]{0,16}",
        marker in prop_oneof![
            Just("nsec1"),
            Just("NSEC1"),
            Just("npub1"),
            Just("lnbc"),
            Just("lntb"),
            Just("lntbs"),
            Just("lnurl"),
            Just("xprv"),
            Just("tprv"),
        ],
        hex40 in "[0-9a-fA-F]{40,48}",
        local in "[a-z0-9._%+-]{1,10}",
        domain in "[a-z0-9-]{1,10}\\.[a-z]{2,4}",
    ) {
        let once = scrub(&input);
        prop_assert_eq!(scrub(&once), once, "scrub must be idempotent");

        prop_assert_eq!(scrub(&format!("{prefix}{marker}{suffix}")), "[redacted]");
        prop_assert_eq!(scrub(&format!("{prefix}{hex40}{suffix}")), "[redacted]");
        prop_assert_eq!(scrub(&format!("{prefix}{local}@{domain}{suffix}")), "[redacted]");
    }

    #[test]
    fn request_context_log_value_strips_controls_and_is_bounded(
        input in ".*",
    ) {
        let out = log_value(&input);
        prop_assert!(!out.chars().any(char::is_control), "log_value must strip all control chars");
        prop_assert!(!out.contains('\n') && !out.contains('\r') && !out.contains('\0'));

        let char_count = out.chars().count();
        if out.starts_with('"') && out.ends_with('"') && char_count >= 2 {
            prop_assert!(char_count <= 2 + 2 * 200);
        } else {
            prop_assert!(char_count <= 200);
            prop_assert!(!out.is_empty());
            prop_assert!(!out.contains([' ', '"', '=']));
        }
    }

    #[test]
    fn telemetry_parse_batch_enforces_event_and_string_bounds(
        sid in "[A-Za-z0-9_-]{16,32}",
        total_events in 0usize..=80usize,
        raw_text in ".{0,260}",
        inject_secret in any::<bool>(),
    ) {
        let text_value = if inject_secret {
            format!("prefix nsec1secretvalue {raw_text}\r\n")
        } else {
            format!("{raw_text}\r\n\x07")
        };
        let events: Vec<serde_json::Value> = (0..total_events)
            .map(|i| {
                if i % 3 == 0 {
                    json!({
                        "ev": "click",
                        "page": "/events/123?secret=1#frag\n",
                        "text": text_value,
                        "el": text_value,
                    })
                } else if i % 3 == 1 {
                    json!({
                        "ev": "mark",
                        "page": "/home",
                        "name": text_value,
                    })
                } else {
                    json!({
                        "ev": "unknown_event_type",
                        "page": "/ignored",
                    })
                }
            })
            .collect();
        let body = serde_json::to_vec(&json!({
            "sid": sid,
            "events": events,
        }))
        .unwrap();

        let batch = parse_batch(&body).expect("well-formed batch must parse");
        prop_assert!(batch.events.len() <= 50, "batch events must be capped at 50");
        prop_assert_eq!(batch.events.len() + batch.skipped, total_events);

        for ev in &batch.events {
            prop_assert!(!ev.page.chars().any(char::is_control));
            prop_assert!(ev.page.chars().count() <= 200);
            prop_assert!(!ev.page.contains('?') && !ev.page.contains('#'));
            for (name, val) in &ev.fields {
                prop_assert!(!val.chars().any(char::is_control));
                prop_assert!(val.chars().count() <= 200);
                if ev.ev == "click" && *name == "text" {
                    prop_assert!(val.chars().count() <= 40);
                }
                if inject_secret {
                    prop_assert_eq!(val.as_str(), "[redacted]");
                }
            }
        }
    }
}
