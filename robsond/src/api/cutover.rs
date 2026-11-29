//! `GET /venue/cutover` and `POST /venue/cutover/certify` (ADR-0056 step
//! 8m-6; 8m PLAN-r4 §6.1-6.3), on the authenticated router. The service is
//! the daemon's, added to the router as an extension by its cutover-mode
//! composition; without it both answer 503.
//!
//! Both handlers require a verified identity themselves, so they answer 401
//! without one even when the router's authentication is unconfigured, before
//! any body, venue request or statement. The certify body is exactly one of
//! `{"report_hash": <64 lowercase hex>}`, `{"resume": <run id>}` or
//! `{"abandon": <run id>}`; anything else is a 400. The run is the service's
//! worker's, so a client that disconnects never cancels it; the handler
//! awaits its outcome for at most 90 s and then answers 202 `running`.
use std::sync::Arc;

use axum::{
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde::Deserialize;
use uuid::Uuid;

use super::ErrorResponse;
use crate::{
    auth::{OperatorAuth, OperatorIdentity},
    cutover_certificate::{Command, CutoverCertificate, Outcome, ShowRefusal, CERTIFY_AWAIT},
};

/// A certify body's byte bound: the longest valid body is far below it.
const MAX_BODY: usize = 1024;

/// Externally tagged: one key, one of three; a second key is a parse error.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CertifyBody {
    ReportHash(String),
    Resume(Uuid),
    Abandon(Uuid),
}

/// The body's one command, or `None` for any other shape: a second key, an
/// unknown key, a hash that is not 64 lowercase hex digits, or a nil run.
fn command(body: &[u8]) -> Option<Command> {
    let hex = |hash: &str| {
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    match serde_json::from_slice::<CertifyBody>(body).ok()? {
        CertifyBody::ReportHash(report_hash) if hex(&report_hash) => {
            Some(Command::Certify { report_hash })
        },
        CertifyBody::Resume(run) if !run.is_nil() => Some(Command::Resume(run)),
        CertifyBody::Abandon(run) if !run.is_nil() => Some(Command::Abandon(run)),
        _ => None,
    }
}

fn fail(status: StatusCode, error: &str) -> Response {
    (status, Json(ErrorResponse { error: error.to_string() })).into_response()
}

fn verified(identity: &OperatorIdentity) -> bool {
    identity.auth == OperatorAuth::Verified
}

const UNAUTHORIZED: &str = "a verified identity is required";
const UNAVAILABLE: &str = "cutover certificate is not available";

/// The outcome's status: complete or abandoned by the operator 200; an
/// unanswered `COMMIT` 202 (read `GET /venue/cutover`); a stopping daemon
/// or an unreadable database 503; any other refusal 409.
fn answer(outcome: &Outcome) -> Response {
    let status = match outcome {
        Outcome::Complete { .. } | Outcome::Abandoned { .. } => StatusCode::OK,
        Outcome::Uncertain { .. } => StatusCode::ACCEPTED,
        Outcome::Refused { error: "stopping" | "unavailable", .. } => {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Outcome::Refused { .. } => StatusCode::CONFLICT,
    };
    (status, Json(outcome)).into_response()
}

/// `GET /venue/cutover`: the venue's run, this process's last run and a
/// fresh report (its database part first, so an unreadable database costs no
/// venue weight).
pub(super) async fn status_handler(
    service: Option<Extension<Arc<CutoverCertificate>>>,
    request: Request,
) -> Response {
    if !request.extensions().get::<OperatorIdentity>().is_some_and(verified) {
        return fail(StatusCode::UNAUTHORIZED, UNAUTHORIZED);
    }
    let Some(Extension(service)) = service else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE);
    };
    match service.show().await {
        Ok(shown) => Json(shown).into_response(),
        Err(ShowRefusal::Busy) => fail(StatusCode::CONFLICT, "busy"),
        Err(ShowRefusal::Unavailable) => fail(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
}

/// `POST /venue/cutover/certify`: identity, then the strict body, then the
/// service's single flight.
pub(super) async fn certify_handler(
    service: Option<Extension<Arc<CutoverCertificate>>>,
    request: Request,
) -> Response {
    let Some(identity) = request
        .extensions()
        .get::<OperatorIdentity>()
        .filter(|identity| verified(identity))
        .cloned()
    else {
        return fail(StatusCode::UNAUTHORIZED, UNAUTHORIZED);
    };
    let body = axum::body::to_bytes(request.into_body(), MAX_BODY).await.ok();
    let Some(command) = body.as_deref().and_then(command) else {
        return fail(
            StatusCode::BAD_REQUEST,
            "a body of exactly one of report_hash, resume or abandon is required",
        );
    };
    let Some(Extension(service)) = service else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE);
    };
    let outcome = match service.submit(command, identity.subject) {
        Ok(outcome) => outcome,
        Err(refused) => return answer(&refused),
    };
    match tokio::time::timeout(CERTIFY_AWAIT, outcome).await {
        Ok(Ok(outcome)) => answer(&outcome),
        Ok(Err(_)) => fail(StatusCode::INTERNAL_SERVER_ERROR, "operation failed"),
        Err(_) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "outcome": "running",
                "detail": "the run continues; read GET /venue/cutover",
            })),
        )
            .into_response(),
    }
}

#[cfg(test)]
#[path = "cutover_tests.rs"]
mod tests;
