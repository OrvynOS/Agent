//! One agent's own web service (a Render web service per agent, AGENT_ID=<id>).
//!
//! - Runs the agent's jobs: fee claims, Copilot and its capabilities' jobs.
//! - Serves the agent's holder chat to the Orvyn web app (over Render's private network),
//!   enforcing the owner-configured request limit for this instance plus the per-holder quota.
//! - GET /health for Render, GET /status for anyone.
//!
//! The orchestrator suspends this service when the agent's subscription lapses.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use orvyn_core::db::{db, Agent};
use orvyn_core::env::env;
use orvyn_core::hosting::{agent_is_serving, not_serving_message};
use orvyn_core::worker::{start_worker, Role, WorkerOptions};
use orvyn_core::{environment, service};
use serde_json::{json, Value};

use crate::shared::{bearer_matches, chat_stream, reply};

struct App {
    id: String,
    agent: RwLock<Option<Agent>>,
    internal_key: String,
    hits: Mutex<VecDeque<Instant>>,
    in_flight: Arc<Mutex<HashSet<String>>>,
}

async fn load(id: &str) -> anyhow::Result<Agent> {
    let row: Option<Agent> = sqlx::query_as("select * from agents where id = $1").bind(id).fetch_optional(db()).await?;
    row.with_context(|| format!("agent {id} not found"))
}

pub async fn run() -> anyhow::Result<()> {
    let id = std::env::var("AGENT_ID").ok().filter(|v| !v.is_empty()).context("AGENT_ID is required")?;
    let port: u16 = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(10000);
    service::init_env()?;
    orvyn_core::db::use_database(orvyn_core::db::pool_for(&env().database_url, 5).map_err(|e| anyhow::anyhow!(e.message))?);

    // Agent config, refreshed so owner changes (rate limit, model, capabilities) apply live.
    let app = Arc::new(App {
        id: id.clone(),
        agent: RwLock::new(Some(load(&id).await?)),
        internal_key: std::env::var("ORVYN_INTERNAL_API_KEY").unwrap_or_default(),
        hits: Mutex::new(VecDeque::new()),
        in_flight: Arc::new(Mutex::new(HashSet::new())),
    });
    {
        let app = app.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(30));
            every.tick().await;
            loop {
                every.tick().await;
                match load(&app.id).await {
                    Ok(a) => *app.agent.write().unwrap() = Some(a),
                    Err(e) => eprintln!("[refresh] {e}"),
                }
            }
        });
    }

    // The hardware this agent runs on, measured here; the orchestrator attests it on chain.
    {
        let id = id.clone();
        tokio::spawn(async move {
            let hw = environment::probe_hardware().await;
            match environment::record_hardware(&id, &hw).await {
                Ok(true) => println!("[environment] hardware recorded"),
                Ok(false) => {}
                Err(e) => eprintln!("[environment] {}", e.message),
            }
        });
    }

    let router = Router::new().route("/health", get(health)).route("/status", get(status)).route("/chat", post(chat)).fallback(|| async { reply(404, json!({ "error": "not found" })) }).with_state(app.clone());
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    let symbol = app.agent.read().unwrap().as_ref().map(|a| a.symbol.clone()).unwrap_or_default();
    println!("Agent {symbol} ({id}) listening on :{port}");
    orvyn_stack::install();
    let worker = start_worker(WorkerOptions { role: Role::Agent, agent_id: Some(id), concurrency: Some(2) });
    axum::serve(listener, router).with_graceful_shutdown(service::shutdown_signal()).await?;
    worker.stop(Duration::from_secs(60)).await;
    Ok(())
}

async fn health(State(app): State<Arc<App>>) -> Response {
    reply(200, json!({ "ok": true, "agent": app.id }))
}

async fn status(State(app): State<Arc<App>>) -> Response {
    let agent = app.agent.read().unwrap().clone();
    let Some(a) = agent else { return reply(200, json!({ "serving": false })) };
    reply(
        200,
        json!({
            "agent": a.id,
            "name": a.name,
            "symbol": a.symbol,
            "serving": agent_is_serving(&a),
            "autopilot": a.autopilot_enabled,
            "paidUntil": a.paid_until.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            "environment": environment::public_environment(&a),
            "rateLimitPerMinute": a.rate_limit_per_minute,
        }),
    )
}

/// Owner-configured rate limit: requests per minute across this instance.
fn allow_request(app: &App, limit: i32) -> bool {
    let now = Instant::now();
    let mut hits = app.hits.lock().unwrap();
    while hits.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60)) {
        hits.pop_front();
    }
    if hits.len() >= limit.max(0) as usize {
        return false;
    }
    hits.push_back(now);
    true
}

/// Holder chat, proxied by the Orvyn web app, which has already verified the holder's wallet
/// sign-in. Holdings and quotas are checked again here.
async fn chat(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    if !bearer_matches(&headers, &app.internal_key) {
        return reply(401, json!({ "error": "unauthorized" }));
    }
    let agent = app.agent.read().unwrap().clone();
    let Some(agent) = agent.filter(agent_is_serving) else {
        let message = app.agent.read().unwrap().as_ref().map(not_serving_message).unwrap_or("This agent is suspended.");
        return reply(402, json!({ "error": message }));
    };
    if !allow_request(&app, agent.rate_limit_per_minute) {
        return reply(429, json!({ "error": format!("This agent is busy (limit {} requests/min). Try again in a minute.", agent.rate_limit_per_minute) }));
    }
    let account = headers.get("x-orvyn-account").and_then(|h| h.to_str().ok()).unwrap_or("").to_string();
    if body.len() > 64_000 {
        return reply(500, json!({ "error": "body too large" }));
    }
    let parsed: Value = match serde_json::from_slice(if body.is_empty() { b"{}" } else { &body }) {
        Ok(v) => v,
        Err(e) => return reply(500, json!({ "error": e.to_string() })),
    };
    let message = parsed["message"].as_str().unwrap_or("");
    if account.is_empty() || message.trim().is_empty() || message.encode_utf16().count() > 2000 {
        return reply(400, json!({ "error": "message must be 1-2000 characters" }));
    }
    let holder = match orvyn_core::auth::holder_status(agent.token_address.as_deref(), &agent.launchpad, agent.min_holding_tokens, &account).await {
        Ok(h) => h,
        Err(e) => return reply(500, json!({ "error": e.message })),
    };
    if !holder.allowed {
        return reply(403, json!({ "error": holder.reason.unwrap_or_else(|| "holders only".into()) }));
    }
    if app.in_flight.lock().unwrap().contains(&account) {
        return reply(429, json!({ "error": "Wait for the current reply to finish." }));
    }
    let quota = match orvyn_stack::sessions::chat::chat_quota(&agent, &account).await {
        Ok(q) => q,
        Err(e) => return reply(500, json!({ "error": e.message })),
    };
    if quota.remaining == 0 {
        return reply(429, json!({ "error": format!("You've used your {} messages for this hour.", quota.limit) }));
    }
    // Taken again under the lock: two requests may have passed the check above together.
    if !app.in_flight.lock().unwrap().insert(account.clone()) {
        return reply(429, json!({ "error": "Wait for the current reply to finish." }));
    }
    let (slots, slot) = (app.in_flight.clone(), account.clone());
    chat_stream(agent, account, message.trim().to_string(), move || {
        slots.lock().unwrap().remove(&slot);
    })
}
