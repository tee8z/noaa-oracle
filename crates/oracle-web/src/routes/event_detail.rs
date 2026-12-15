use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use uuid::Uuid;

use super::htmx::{Render, page_or_fragment};
use crate::{
    port::{EventLookupError, WebState},
    templates::pages::event_detail::{
        SettlementQuality, event_detail_fragment, event_detail_page, event_not_found_fragment,
        event_not_found_page, event_unavailable_fragment, event_unavailable_page,
    },
};

/// Handler for the event detail page (GET /events/{id}).
/// Returns the full page for normal requests and only the content for htmx,
/// which swaps it into the page's existing layout.
pub async fn event_detail_handler<S: WebState>(
    operator: Option<axum::Extension<super::OperatorView>>,
    headers: HeaderMap,
    State(state): State<Arc<S>>,
    Path(event_id): Path<Uuid>,
) -> Response {
    match state.get_event(event_id).await {
        Ok(event) => {
            let now = time::OffsetDateTime::now_utc();
            // The page says only whether the outcome is signed. The settlement
            // pass keeps its own record of why an event waits (`settlement_block`
            // in the API), so the page runs no quality query of its own.
            let quality = if event.attestation.is_signed() {
                SettlementQuality::Signed
            } else {
                SettlementQuality::Unsigned
            };
            if operator.is_some() {
                let next = event
                    .settlement_block
                    .as_ref()
                    .map(|block| state.next_attempt(event.id, event.signing_date, block));
                return page_or_fragment(
                    crate::templates::pages::event_detail::operator_event_detail(
                        &event,
                        now,
                        quality,
                        next,
                        matches!(super::htmx::render(&headers), Render::Page),
                    )
                    .into_string(),
                );
            }
            page_or_fragment(
                match super::htmx::render(&headers) {
                    Render::Page => event_detail_page(&event, now, quality),
                    _ => event_detail_fragment(&event, now, quality),
                }
                .into_string(),
            )
        }
        Err(EventLookupError::NotFound) => {
            let html = match super::htmx::render(&headers) {
                Render::Page => event_not_found_page(event_id),
                _ => event_not_found_fragment(event_id),
            };
            (StatusCode::NOT_FOUND, page_or_fragment(html.into_string())).into_response()
        }
        Err(EventLookupError::Unavailable(error)) => {
            log::error!("event page {event_id}: {error}");
            let html = match super::htmx::render(&headers) {
                Render::Page => event_unavailable_page(event_id),
                _ => event_unavailable_fragment(event_id),
            };
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                page_or_fragment(html.into_string()),
            )
                .into_response()
        }
    }
}
