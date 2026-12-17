//! Deterministic 6-hour UTC synoptic block precipitation phase classifier.
//!
//! Shared by NDFD forecast baselines and MRMS + METAR observed settlement so both sides
//! classify the exact same 6-hour UTC blocks (`00Z-06Z`, `06Z-12Z`, `12Z-18Z`, `18Z-00Z`)
//! into `Dry`, `Rain`, `Mix`, or `Snow`, partitioning liquid equivalent cleanly:
//! `precip_amt = rain_amt + mix_amt + snow_liquid_amt`.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Minimum hourly/6-hour MRMS accumulation (inches) required to count as measurable wet weather
/// for phase classification, preventing trace flurries from flipping a dry/rain block to `Mix`.
const WET_THRESHOLD_IN: f64 = 0.01;

/// Residual liquid threshold (inches) above `snow / snow_ratio` in an NDFD 6h period
/// before classifying a snowy forecast block as `Mix`.
const RESIDUAL_RAIN_THRESHOLD_IN: f64 = 0.02;

/// Canonical precipitation phase encoded as discrete floats in oracle readings
/// (`0.0 = Dry`, `1.0 = Rain`, `2.0 = Mix`, `3.0 = Snow`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrecipPhase {
    Dry,
    Rain,
    Mix,
    Snow,
}

impl PrecipPhase {
    pub const fn as_f64(self) -> f64 {
        match self {
            Self::Dry => 0.0,
            Self::Rain => 1.0,
            Self::Mix => 2.0,
            Self::Snow => 3.0,
        }
    }

    pub fn from_f64(value: f64) -> Option<Self> {
        if !value.is_finite() {
            return None;
        }
        match value.round() as i64 {
            0 if (value - 0.0).abs() < 1e-6 => Some(Self::Dry),
            1 if (value - 1.0).abs() < 1e-6 => Some(Self::Rain),
            2 if (value - 2.0).abs() < 1e-6 => Some(Self::Mix),
            3 if (value - 3.0).abs() < 1e-6 => Some(Self::Snow),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dry => "dry",
            Self::Rain => "rain",
            Self::Mix => "mix",
            Self::Snow => "snow",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "dry" => Some(Self::Dry),
            "rain" => Some(Self::Rain),
            "mix" => Some(Self::Mix),
            "snow" => Some(Self::Snow),
            _ => None,
        }
    }
}

/// Phase presence flags parsed from either NDFD `<weather>` tags or METAR `wx_string`/`raw_text`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhaseFlags {
    pub liquid: bool,
    pub snow: bool,
    pub freezing_or_ice: bool,
    pub pwino: bool,
}

impl PhaseFlags {
    pub fn merge(&mut self, other: Self) {
        self.liquid |= other.liquid;
        self.snow |= other.snow;
        self.freezing_or_ice |= other.freezing_or_ice;
        self.pwino |= other.pwino;
    }

    pub fn any_precip(self) -> bool {
        self.liquid || self.snow || self.freezing_or_ice
    }
}

/// Result of classifying one 6-hour UTC synoptic block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlockSplit {
    pub phase: PrecipPhase,
    pub total_liquid_in: f64,
    pub rain_in: f64,
    pub mix_in: f64,
    pub snow_liquid_in: f64,
}

/// Parse normalized NDFD weather tags (comma-separated, e.g. `"rain,snow"` or `"freezing_rain"`).
fn parse_ndfd_weather_tags(tags: Option<&str>) -> PhaseFlags {
    let mut flags = PhaseFlags::default();
    let Some(tags) = tags else {
        return flags;
    };
    for tag in tags.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match tag {
            "rain" | "drizzle" => flags.liquid = true,
            "snow" => flags.snow = true,
            "freezing_rain" | "freezing_drizzle" | "sleet" | "ice" | "mix" => {
                flags.freezing_or_ice = true;
            }
            _ => {}
        }
    }
    flags
}

/// Normalize an NDFD DWML `<value weather-type="...">` attribute into a canonical phase tag.
pub fn normalize_ndfd_weather_type(weather_type: &str) -> Option<&'static str> {
    let lower = weather_type.trim().to_ascii_lowercase();
    if lower.contains("freezing rain") {
        Some("freezing_rain")
    } else if lower.contains("freezing drizzle") {
        Some("freezing_drizzle")
    } else if lower.contains("sleet") || lower.contains("ice pellets") || lower.contains("hail") {
        Some("sleet")
    } else if lower.contains("snow") {
        Some("snow")
    } else if lower.contains("rain") {
        Some("rain")
    } else if lower.contains("drizzle") {
        Some("drizzle")
    } else {
        None
    }
}

/// Parse METAR present-weather and remarks tokens into [`PhaseFlags`].
pub fn parse_metar_phase_flags(raw_text: &str, wx_string: Option<&str>) -> PhaseFlags {
    let mut flags = PhaseFlags::default();

    if let Some(wx) = wx_string {
        for token in wx.split_whitespace() {
            classify_wx_token(token, &mut flags);
        }
    }

    let mut in_remarks = false;
    for token in raw_text.split_whitespace().skip(2) {
        let token = token.trim_end_matches('=');
        if token == "RMK" {
            in_remarks = true;
            continue;
        }
        if in_remarks {
            if token == "PWINO" {
                flags.pwino = true;
            }
            classify_remark_token(token, &mut flags);
        } else {
            classify_wx_token(token, &mut flags);
        }
    }

    flags
}

fn classify_wx_token(raw_token: &str, flags: &mut PhaseFlags) {
    let token = raw_token.trim_start_matches(['+', '-']);
    if token.len() < 2 || token.len() > 9 || !token.bytes().all(|b| b.is_ascii_uppercase()) {
        return;
    }
    // Ignore vicinity-only ("VC...") phenomena: not falling at the station gauge.
    if token.starts_with("VC") {
        return;
    }
    if token.contains("FZRA")
        || token.contains("FZDZ")
        || token.contains("PL")
        || token.contains("IC")
        || token.contains("GR")
        || token.contains("GS")
        || token.contains("UP")
    {
        flags.freezing_or_ice = true;
        return;
    }
    let has_snow = token.contains("SN") || token.contains("SG");
    let has_rain = token.contains("RA") || token.contains("DZ");
    if has_snow {
        flags.snow = true;
    }
    if has_rain {
        flags.liquid = true;
    }
}

fn classify_remark_token(token: &str, flags: &mut PhaseFlags) {
    // Beginning/ending remarks (e.g. RAB15, SNE42, FZRAB05, PLB20) carry phase evidence
    // for precipitation that occurred between routine hourly METAR snapshots.
    for prefix in [
        "FZRAB", "FZRAE", "FZDZB", "FZDZE", "PLB", "PLE", "ICB", "ICE", "GRB", "GRE", "GSB", "GSE",
        "UPB", "UPE",
    ] {
        if token.contains(prefix) {
            flags.freezing_or_ice = true;
        }
    }
    for prefix in ["SNB", "SNE", "SGB", "SGE", "SNINCR"] {
        if token.contains(prefix) {
            flags.snow = true;
        }
    }
    // Check RA/DZ remarks only when not preceded by FZ.
    for prefix in ["RAB", "RAE", "DZB", "DZE"] {
        if let Some(pos) = token.find(prefix)
            && !token[..pos].ends_with("FZ")
        {
            flags.liquid = true;
        }
    }
}

/// Classify a single 6-hour NDFD forecast block into `Dry`, `Rain`, `Mix`, or `Snow`.
pub fn classify_forecast_block(
    qpf_in: f64,
    snow_in: f64,
    ice_in: f64,
    snow_ratio: Option<f64>,
    wx_tags: Option<&str>,
) -> Result<BlockSplit, &'static str> {
    if !qpf_in.is_finite() || !snow_in.is_finite() || !ice_in.is_finite() {
        return Err("non-finite NDFD precipitation forecast value");
    }
    if qpf_in < 0.0 || snow_in < 0.0 || ice_in < 0.0 {
        return Err("negative NDFD precipitation forecast value");
    }
    if qpf_in == 0.0 && snow_in == 0.0 && ice_in == 0.0 {
        return Ok(BlockSplit {
            phase: PrecipPhase::Dry,
            total_liquid_in: 0.0,
            rain_in: 0.0,
            mix_in: 0.0,
            snow_liquid_in: 0.0,
        });
    }

    let wx = parse_ndfd_weather_tags(wx_tags);
    let phase = if ice_in > 0.0 || wx.freezing_or_ice {
        PrecipPhase::Mix
    } else if snow_in > 0.0 {
        // Check if liquid rain is also forecast alongside snow in this 6-hour period.
        let excess_liquid = match snow_ratio.filter(|r| r.is_finite() && *r > 0.0) {
            Some(ratio) => (qpf_in - (snow_in / ratio)) > RESIDUAL_RAIN_THRESHOLD_IN,
            None => false,
        };
        if wx.liquid || excess_liquid {
            PrecipPhase::Mix
        } else {
            PrecipPhase::Snow
        }
    } else if qpf_in > 0.0 {
        if wx.snow {
            PrecipPhase::Mix
        } else {
            PrecipPhase::Rain
        }
    } else {
        PrecipPhase::Dry
    };

    Ok(split_liquid(phase, qpf_in))
}

/// One hour of observed MRMS liquid equivalent paired with METAR phase reports in that hour.
#[derive(Clone, Debug)]
pub struct ObservedHour<'a> {
    pub start: OffsetDateTime,
    pub end: OffsetDateTime,
    pub liquid_in: f64,
    pub reports: &'a [(bool, PhaseFlags)], // (verified, flags)
}

/// Classify a single 6-hour observed block (6 × 1h MRMS Pass2 + METAR present weather).
pub fn classify_observed_block(hours: &[ObservedHour<'_>]) -> Result<BlockSplit, &'static str> {
    let total: f64 = hours.iter().map(|h| h.liquid_in).sum();
    if !total.is_finite() || total < 0.0 {
        return Err("invalid MRMS liquid total");
    }
    if total < WET_THRESHOLD_IN {
        return Ok(BlockSplit {
            phase: PrecipPhase::Dry,
            total_liquid_in: total,
            rain_in: 0.0,
            mix_in: 0.0,
            snow_liquid_in: 0.0,
        });
    }

    let mut combined = PhaseFlags::default();
    let mut saw_wet_hour = false;

    for hour in hours {
        if hour.liquid_in < WET_THRESHOLD_IN {
            continue;
        }
        saw_wet_hour = true;
        let mut hour_flags = PhaseFlags::default();
        let mut usable_reports = 0usize;
        for &(verified, flags) in hour.reports {
            if flags.pwino {
                return Err("present-weather sensor outage (PWINO) during wet hour");
            }
            if verified {
                usable_reports += 1;
                hour_flags.merge(flags);
            }
        }
        if usable_reports == 0 {
            return Err("no verified METAR present-weather report during wet hour");
        }
        combined.merge(hour_flags);
    }

    // If total >= 0.01" across the 6h block from sub-0.01" drizzle/snow hours, inspect all nonzero hours.
    if !saw_wet_hour {
        for hour in hours.iter().filter(|h| h.liquid_in > 0.0) {
            for &(verified, flags) in hour.reports {
                if flags.pwino {
                    return Err("present-weather sensor outage (PWINO) during wet hour");
                }
                if verified {
                    combined.merge(flags);
                }
            }
        }
    }

    let phase = if combined.freezing_or_ice || (combined.liquid && combined.snow) {
        PrecipPhase::Mix
    } else if combined.snow {
        PrecipPhase::Snow
    } else if combined.liquid {
        PrecipPhase::Rain
    } else {
        // MRMS recorded >= 0.01" liquid in the 1 km pixel, but METARs reported no wx_string
        // (e.g. brief shower between observations or missing present-weather code).
        return Err("wet MRMS block lacks METAR precipitation phase evidence");
    };

    Ok(split_liquid(phase, total))
}

fn split_liquid(phase: PrecipPhase, total_liquid_in: f64) -> BlockSplit {
    match phase {
        PrecipPhase::Dry => BlockSplit {
            phase,
            total_liquid_in,
            rain_in: 0.0,
            mix_in: 0.0,
            snow_liquid_in: 0.0,
        },
        PrecipPhase::Rain => BlockSplit {
            phase,
            total_liquid_in,
            rain_in: total_liquid_in,
            mix_in: 0.0,
            snow_liquid_in: 0.0,
        },
        PrecipPhase::Mix => BlockSplit {
            phase,
            total_liquid_in,
            rain_in: 0.0,
            mix_in: total_liquid_in,
            snow_liquid_in: 0.0,
        },
        PrecipPhase::Snow => BlockSplit {
            phase,
            total_liquid_in,
            rain_in: 0.0,
            mix_in: 0.0,
            snow_liquid_in: total_liquid_in,
        },
    }
}

/// Roll up per-block phases into a single window-level [`PrecipPhase`].
pub fn summarize_window_phase(blocks: &[PrecipPhase]) -> PrecipPhase {
    let mut saw_rain = false;
    let mut saw_snow = false;
    for &phase in blocks {
        match phase {
            PrecipPhase::Dry => {}
            PrecipPhase::Rain => saw_rain = true,
            PrecipPhase::Snow => saw_snow = true,
            PrecipPhase::Mix => return PrecipPhase::Mix,
        }
    }
    match (saw_rain, saw_snow) {
        (false, false) => PrecipPhase::Dry,
        (true, false) => PrecipPhase::Rain,
        (false, true) => PrecipPhase::Snow,
        (true, true) => PrecipPhase::Mix,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn classifies_forecast_blocks_for_dry_rain_snow_and_mix() {
        assert_eq!(
            classify_forecast_block(0.0, 0.0, 0.0, None, None)
                .unwrap()
                .phase,
            PrecipPhase::Dry
        );
        let rain = classify_forecast_block(0.35, 0.0, 0.0, None, Some("rain")).unwrap();
        assert_eq!(rain.phase, PrecipPhase::Rain);
        assert_eq!(rain.rain_in, 0.35);
        assert_eq!(rain.mix_in, 0.0);

        let snow = classify_forecast_block(0.20, 2.0, 0.0, Some(10.0), Some("snow")).unwrap();
        assert_eq!(snow.phase, PrecipPhase::Snow);
        assert_eq!(snow.rain_in, 0.0);
        assert_eq!(snow.mix_in, 0.0);

        let mix_ice =
            classify_forecast_block(0.25, 0.0, 0.10, None, Some("freezing_rain")).unwrap();
        assert_eq!(mix_ice.phase, PrecipPhase::Mix);
        assert_eq!(mix_ice.mix_in, 0.25);

        let mix_changeover =
            classify_forecast_block(0.40, 1.0, 0.0, Some(10.0), Some("rain,snow")).unwrap();
        assert_eq!(mix_changeover.phase, PrecipPhase::Mix);
        assert_eq!(mix_changeover.mix_in, 0.40);
    }

    #[test]
    fn parses_metar_phase_flags_and_remarks() {
        let rain = parse_metar_phase_flags(
            "KORD 171251Z 18010KT 5SM -RA BR OVC012 05/03 A2992 RMK AO2 RAB12",
            Some("-RA BR"),
        );
        assert!(rain.liquid && !rain.snow && !rain.freezing_or_ice && !rain.pwino);

        let fzra = parse_metar_phase_flags(
            "KBUF 171254Z 04012KT 2SM -FZRA PL OVC008 M01/M02 A3001 RMK AO2 FZRAB10",
            Some("-FZRA PL"),
        );
        assert!(fzra.freezing_or_ice && !fzra.liquid);

        let pwino = parse_metar_phase_flags(
            "KDSM 171254Z 35008KT 10SM CLR 00/M05 A3010 RMK AO2 PWINO",
            None,
        );
        assert!(pwino.pwino);
    }

    #[test]
    fn observed_block_ignores_dry_hour_flurries_and_detects_changeover_mix() {
        let snow_flurry = [(
            true,
            PhaseFlags {
                snow: true,
                ..Default::default()
            },
        )];
        let rain_only = [(
            true,
            PhaseFlags {
                liquid: true,
                ..Default::default()
            },
        )];
        let t0 = datetime!(2026-12-17 06:00 UTC);
        // Dry hour with trace flurry (<0.01") + wet hour with pure rain -> stays Rain!
        let hours = vec![
            ObservedHour {
                start: t0,
                end: t0 + time::Duration::HOUR,
                liquid_in: 0.0,
                reports: &snow_flurry,
            },
            ObservedHour {
                start: t0 + time::Duration::HOUR,
                end: t0 + time::Duration::hours(2),
                liquid_in: 0.20,
                reports: &rain_only,
            },
        ];
        let split = classify_observed_block(&hours).unwrap();
        assert_eq!(split.phase, PrecipPhase::Rain);
        assert_eq!(split.rain_in, 0.20);

        // Wet rain hour + wet snow hour in the same 6h block -> Mix!
        let mix_hours = vec![
            ObservedHour {
                start: t0,
                end: t0 + time::Duration::HOUR,
                liquid_in: 0.12,
                reports: &rain_only,
            },
            ObservedHour {
                start: t0 + time::Duration::HOUR,
                end: t0 + time::Duration::hours(2),
                liquid_in: 0.15,
                reports: &snow_flurry,
            },
        ];
        let mix = classify_observed_block(&mix_hours).unwrap();
        assert_eq!(mix.phase, PrecipPhase::Mix);
        assert!((mix.mix_in - 0.27).abs() < 1e-9);
    }

    #[test]
    fn summarizes_window_phase_across_blocks() {
        assert_eq!(
            summarize_window_phase(&[PrecipPhase::Dry, PrecipPhase::Dry]),
            PrecipPhase::Dry
        );
        assert_eq!(
            summarize_window_phase(&[PrecipPhase::Dry, PrecipPhase::Rain]),
            PrecipPhase::Rain
        );
        assert_eq!(
            summarize_window_phase(&[PrecipPhase::Snow, PrecipPhase::Dry]),
            PrecipPhase::Snow
        );
        assert_eq!(
            summarize_window_phase(&[PrecipPhase::Rain, PrecipPhase::Snow]),
            PrecipPhase::Mix
        );
        assert_eq!(
            summarize_window_phase(&[PrecipPhase::Dry, PrecipPhase::Mix]),
            PrecipPhase::Mix
        );
    }
}
