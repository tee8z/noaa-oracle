use maud::{DOCTYPE, Markup, html};

use crate::{
    page_context,
    templates::{
        assets,
        components::{tabs, theme_toggle},
    },
};

pub struct PageConfig<'a> {
    pub title: &'a str,
    pub current_page: CurrentPage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CurrentPage {
    Dashboard,
    Events,
    RawData,
}

pub fn base(config: &PageConfig, content: Markup) -> Markup {
    // The request this page answers, and whether telemetry.js runs on it.
    let (rid, telemetry) =
        page_context::current(|context| (Some(context.rid.clone()), context.telemetry))
            .unwrap_or((None, false));
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="UTF-8";
                meta name="viewport" content="width=device-width, initial-scale=1.0";
                title { (config.title) }
                meta name="htmx-config" content=(HTMX_CONFIG);
                @if let Some(rid) = &rid {
                    meta name="request-id" content=(rid);
                }
                @if telemetry {
                    meta name="telemetry" content="on";
                }
                // Applies the saved theme before the page paints.
                script src=(assets::HEAD_JS.url) {}
                link rel="stylesheet" href=(assets::BULMA_CSS.url);
                link rel="stylesheet" href=(assets::SITE_CSS.url);
                script defer src=(assets::HTMX_JS.url) {}
                script defer src=(assets::SITE_JS.url) {}
                @if config.current_page == CurrentPage::RawData {
                    script defer src=(assets::RAW_DATA_JS.url) {}
                }
            }
            body {
                a href="#main-content" class="skip-link" { "Skip to main content" }
                div class="container site" {
                    header class="site-header" {
                        a href="/" class="site-title" { "4cast Truth Oracle" }
                        div class="site-actions" {
                            (theme_toggle())
                            a href="/docs" class="button is-small site-docs" { "API docs" }
                            a href="https://github.com/tee8z/noaa-oracle" class="site-github"
                              rel="noopener noreferrer"
                              aria-label="Source on GitHub" {
                                (github_icon())
                            }
                        }
                    }
                    (tabs(config.current_page, false))
                    main id="main-content" tabindex="-1" {
                        (content)
                    }
                }
            }
        }
    }
}

/// What htmx swaps into `#main-content` when a tab or link opens a page:
/// the page's content, its title, and the tabs out of band.
pub fn page_fragment(config: &PageConfig, content: Markup) -> Markup {
    html! {
        title { (config.title) }
        (tabs(config.current_page, true))
        (content)
    }
}

/// htmx 4 settings. htmx 4 has no switch for `eval` or for scripts in
/// swapped HTML; the Content-Security-Policy (`policy.rs`) blocks both, and
/// the markup uses neither `hx-on` nor `js:` values. Here: requests only to
/// this site (the default, stated), a 10 s limit instead of 60 s, loading
/// styles from our stylesheet rather than an injected one, and only our
/// Trusted Types extension (`htmx_security.js`). History needs no setting: htmx 4
/// keeps no copies in localStorage, and going back re-requests the page
/// with `HX-History-Restore-Request`.
pub const HTMX_CONFIG: &str = r#"{"mode":"same-origin","defaultTimeout":10000,"includeIndicatorCSS":false,"extensions":"trusted-types"}"#;

fn github_icon() -> Markup {
    html! {
        svg height="24" width="24" viewBox="0 0 16 16" version="1.1" aria-hidden="true"
            fill="currentColor" {
            path d="M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27.68 0 1.36.09 2 .27 1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.013 8.013 0 0016 8c0-4.42-3.58-8-8-8z" {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page_context::{PageContext, scope};

    const CONFIG: PageConfig = PageConfig {
        title: "Test",
        current_page: CurrentPage::Dashboard,
    };

    #[tokio::test]
    async fn pages_carry_their_request_id_and_the_telemetry_switch() {
        let outside = base(&CONFIG, html! {}).into_string();
        assert!(!outside.contains("request-id"));
        assert!(!outside.contains("name=\"telemetry\""));

        for telemetry in [false, true] {
            let rid = uuid::Uuid::now_v7().to_string();
            let context = PageContext {
                rid: rid.clone(),
                telemetry,
            };
            let page = scope(context, async { base(&CONFIG, html! {}).into_string() }).await;
            assert!(page.contains(&format!("<meta name=\"request-id\" content=\"{rid}\">")));
            assert_eq!(
                page.contains("<meta name=\"telemetry\" content=\"on\">"),
                telemetry
            );
        }
    }
}
