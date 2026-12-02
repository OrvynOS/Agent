//! Pieces both modes use: JSON replies, bearer checks, and chat streamed as server-sent events.

use std::convert::Infallible;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use orvyn_stack::sessions::chat::{stream_chat, ChatEvent};
use orvyn_core::db::Agent;
use serde_json::Value;
use subtle::ConstantTimeEq;

pub fn reply(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), axum::Json(body)).into_response()
}

/// `Authorization: Bearer <secret>`, compared in constant time; secrets under 16 characters never match.
pub fn bearer_matches(headers: &HeaderMap, secret: &str) -> bool {
    let given = headers.get("authorization").and_then(|h| h.to_str().ok()).unwrap_or("");
    let given = given.strip_prefix("Bearer ").unwrap_or(given);
    secret.len() >= 16 && given.len() == secret.len() && bool::from(given.as_bytes().ct_eq(secret.as_bytes()))
}

/// Run a chat turn and stream its events as `data: {json}\n\n`. `done` runs when the turn ends
/// (to release the caller's in-flight slot), whether or not the client stayed.
pub fn chat_stream(agent: Agent, account_id: String, message: String, done: impl FnOnce() + Send + 'static) -> Response {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ChatEvent>();
    tokio::spawn(async move {
        let errors = tx.clone();
        if let Err(e) = stream_chat(Arc::new(agent), &account_id, &message, tx).await {
            let _ = errors.send(ChatEvent::Error { message: e.message });
        }
        done();
    });
    let body = tokio_stream::wrappers::UnboundedReceiverStream::new(rx).map(|event| Ok::<_, Infallible>(format!("data: {}\n\n", serde_json::to_string(&event).unwrap())));
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache, no-transform")
        .body(Body::from_stream(body))
        .unwrap()
}

pub fn now_unix() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}
