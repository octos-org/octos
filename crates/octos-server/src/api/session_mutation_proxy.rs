//! Bounded waits for the shared session store lock.
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use octos_bus::SessionManager;
use tokio::sync::{Mutex, OwnedMutexGuard};

pub(super) const WAIT_LIMIT: Duration = Duration::from_secs(3);

pub(super) async fn lock_sessions(
    sessions: Arc<Mutex<SessionManager>>,
) -> Result<OwnedMutexGuard<SessionManager>, tokio::time::error::Elapsed> {
    tokio::time::timeout(WAIT_LIMIT, sessions.lock_owned()).await
}

pub(super) fn busy_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "session storage is busy; please retry",
    )
        .into_response()
}
