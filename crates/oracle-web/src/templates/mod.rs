pub mod assets;
pub mod components;
pub mod fragments;
pub mod layouts;
pub mod pages;

#[cfg(test)]
mod tests {
    use crate::templates::{
        layouts::{CurrentPage, PageConfig, base},
        pages::raw_data::raw_data_content,
    };
    use time::macros::datetime;

    fn hex_rgb(hex: &str) -> (f64, f64, f64) {
        let h = hex.trim_start_matches('#');
        let parse = |s: &str| u8::from_str_radix(s, 16).unwrap() as f64 / 255.0;
        if h.len() == 3 {
            let mut cs = h.chars();
            let expand = |c: char| parse(&format!("{c}{c}"));
            (
                expand(cs.next().unwrap()),
                expand(cs.next().unwrap()),
                expand(cs.next().unwrap()),
            )
        } else {
            (parse(&h[0..2]), parse(&h[2..4]), parse(&h[4..6]))
        }
    }

    fn luminance(hex: &str) -> f64 {
        let (r, g, b) = hex_rgb(hex);
        let lin = |c: f64| {
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
    }

    fn contrast(a: &str, b: &str) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn custom_ui_palette_and_map_tokens_meet_wcag_aa() {
        let styles = include_str!("styles.css");
        let events = include_str!("fragments/events/events.css");
        let weather = include_str!("fragments/weather/weather.css");
        let raw = include_str!("pages/raw_data/raw_data.css");

        // Checked status chips & count/unlisted text meet 4.5:1 AA
        assert!(events.contains("background: #1e40af;"));
        assert!(events.contains("color: #dbeafe;"));
        assert!(contrast("#ffffff", "#1e40af") >= 4.5);
        assert!(contrast("#dbeafe", "#1e40af") >= 4.5);
        assert!(contrast("#ffffff", "#1d4ed8") >= 4.5);
        assert!(contrast("#dbeafe", "#1d4ed8") >= 4.5);

        // Light map borders meet >= 3:1 non-text contrast
        assert!(weather.contains("--map-border: #526478;"));
        assert!(weather.contains("border: 1px solid #64748b;"));
        assert!(contrast("#526478", "#d8e3ee") >= 3.0);
        assert!(contrast("#64748b", "#f2f6fb") >= 3.0);

        // Dark mode pin ring contrasts with all five pastel temperature fills (>= 3:1)
        assert!(styles.contains("--pin-ring: #0f172a;"));
        for fill in ["#d1fae5", "#a7f3d0", "#5eead4", "#c4b5fd", "#a78bfa"] {
            assert!(
                contrast("#0f172a", fill) >= 3.0,
                "dark pin ring #0f172a vs {fill} fell below 3:1"
            );
        }
        assert!(weather.contains("stroke: #cbd5e1;"));
        assert!(contrast("#cbd5e1", "#3d5168") >= 3.0);

        // Dark mode SQL error notification meets >= 4.5:1
        assert!(raw.contains("background: #3b1219;"));
        assert!(raw.contains("color: #fecdd3;"));
        assert!(contrast("#fecdd3", "#3b1219") >= 4.5);
    }

    #[test]
    fn base_layout_and_raw_data_include_accessibility_landmarks() {
        let page = base(
            &PageConfig {
                title: "Test",
                current_page: CurrentPage::RawData,
            },
            raw_data_content(datetime!(2026-01-18 12:00 UTC)),
        )
        .into_string();

        assert!(page.contains(r#"class="skip-link""#));
        assert!(page.contains(r#"id="main-content" tabindex="-1""#));
        assert!(page.contains(r#"aria-label="Switch between light and dark theme""#));
        assert!(page.contains(r#"aria-pressed="false""#));
        assert!(page.contains(r#"<h1 class="title is-5">NOAA forecast and observation data</h1>"#));
        assert!(page.contains(r#"for="forecasts-schema""#));
        assert!(page.contains(r#"for="observations-schema""#));
        assert!(page.contains(r#"role="region" aria-label="Query results""#));
        assert!(page.contains(r#"id="clearQuery" type="button""#));
    }
}
