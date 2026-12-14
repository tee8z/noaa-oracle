use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::HeaderMap,
    response::Response,
};
use serde::Deserialize;
use time::OffsetDateTime;

use super::htmx::{Render, page_or_fragment};
use crate::{
    port::{EventListQuery, WebState},
    templates::{
        fragments::events::{EventFilters, EventsPage, PAGE_SIZE, events_list, events_section},
        pages::events::{events_fragment, events_page},
    },
};

#[derive(Debug, Deserialize, Default)]
pub struct EventsQuery {
    /// `live`, `running`, `completed` or `signed`; empty for all.
    pub status: Option<String>,
    /// `show` to include unlisted events.
    pub unlisted: Option<String>,
    /// Event id: show the page of events created before it.
    pub before: Option<String>,
}

/// Handler for the events page (GET /events). The filters replace
/// `#events`; the 30-second refresh and the page links replace
/// `#events-list`.
pub async fn events_handler<S: WebState>(
    operator: Option<axum::Extension<super::OperatorView>>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
    State(state): State<Arc<S>>,
) -> Response {
    let filters = EventFilters::parse(
        query.status.as_deref(),
        if operator.is_some() {
            query.unlisted.as_deref()
        } else {
            None
        },
        query.before.as_deref(),
    );
    let list = EventListQuery {
        status: filters.status,
        include_unlisted: filters.show_unlisted,
        before: filters.before,
        // One more than a page says whether an older page exists.
        limit: PAGE_SIZE + 1,
    };
    // Counted both ways, so the chips can show unlisted events beside the
    // listed ones while the list leaves them out.
    let (events, listed, all) = tokio::join!(
        state.event_page(&list),
        state.event_counts(false),
        state.event_counts(operator.is_some())
    );
    let mut events = events.unwrap_or_else(|error| {
        log::error!("events page: {error}");
        vec![]
    });
    let [listed, all] = [listed, all].map(|counts| {
        let mut counts = counts.unwrap_or_else(|error| {
            log::error!("event counts: {error}");
            Default::default()
        });
        if operator.is_none() {
            counts.unlisted = 0;
        }
        counts
    });
    let counts = if filters.show_unlisted { all } else { listed };
    let older = (events.len() > PAGE_SIZE).then(|| {
        events.truncate(PAGE_SIZE);
        events.last().and_then(|event| event.id.parse().ok())
    });
    let page = EventsPage {
        events: &events,
        counts,
        all,
        filters,
        older: older.flatten(),
        now: OffsetDateTime::now_utc(),
    };
    page_or_fragment(
        match super::htmx::render(&headers) {
            Render::Page => events_page(&page),
            Render::Content => events_fragment(&page),
            Render::Part(target) if target == "events-list" => events_list(&page),
            Render::Part(_) => events_section(&page),
        }
        .into_string(),
    )
}
