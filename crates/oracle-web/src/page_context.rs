//! Per-request page metadata (request id and browser telemetry toggle) read by
//! the base HTML layout during rendering.

use std::future::Future;

tokio::task_local! {
    static CURRENT: PageContext;
}

/// Request metadata embedded in `<head>` by the base layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageContext {
    pub rid: String,
    pub telemetry: bool,
}

/// Runs `future` with `context` active for HTML page rendering.
pub async fn scope<F: Future>(context: PageContext, future: F) -> F::Output {
    CURRENT.scope(context, future).await
}

/// Reads the active [`PageContext`] if rendering inside a request.
pub fn current<T>(f: impl FnOnce(&PageContext) -> T) -> Option<T> {
    CURRENT.try_with(f).ok()
}
