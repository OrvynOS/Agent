//! A self-hosted Orvyn agent: one agent on your own server, configured only by environment
//! variables, with your own keys and an embedded database (Postgres, kept in DATA_DIR). No Orvyn
//! hosting, subscription or Privy account needed.
//!
//! - Signs with AGENT_PRIVATE_KEY (and AGENT_ASTER_KEY for perps), every signature checked by
//!   Orvyn's wallet policy first (caps, allowed contracts, no transfers out).
//! - Runs its Copilot and capabilities' jobs with your AI key.
//! - GET /health and /status; POST /chat (Bearer CHAT_TOKEN) to talk to it, streamed as SSE.
//!
//! Required: AGENT_PRIVATE_KEY, OWNER_ADDRESS, AGENT_NAME, AI_PROVIDER, AI_MODEL, AI_API_KEY.
//! Optional: AGENT_ID (default "self"), AGENT_SYMBOL, AGENT_HANDLE, AGENT_DESCRIPTION, PERSONA,
//! STRATEGY, CAPABILITIES (what to turn on, see agent.env.example), AUTOPILOT (on/off),
//! AUTOPILOT_INTERVAL_MIN, CHAT_TOKEN, DATA_DIR (default ./data), PORT (default 8080),
//! BSC_RPC_URL, AGENT_ASTER_KEY, the WALLET_* policy caps, and ORVYN_CONNECT=on (with
//! ORVYN_API_URL) to give it a public page and activity feed on Orvyn; ORVYN_RNG=on (with
//! ORVYN_CONNECT) to help run Orvyn's randomness and price networks.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use alloy::signers::local::PrivateKeySigner;
use alloy::signers::Signer;
use anyhow::{bail, Context, Result};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use base64::Engine;
use orvyn_core::db::{db, Agent};
use orvyn_core::secrets::{encrypt_secret, secret_hint, SecretKind};
use orvyn_core::worker::{start_worker, Role, WorkerOptions};
use orvyn_core::{capabilities, environment, evm, service};
use orvyn_node::api::Api;
use orvyn_node::crypto::NodeKey;
use orvyn_node::node::{tick, Observer, Settings, State as NodeState};
use orvyn_node::prices::{observation, Sources};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::shared::{bearer_matches, chat_stream, now_unix, reply};

fn need(key: &str) -> Result<String> {
    std::env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).with_context(|| format!("{key} is required (see crates/agent/README.md)"))
}
fn opt(key: &str) -> Option<String> {
    std::env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}
fn on(key: &str) -> bool {
    opt(key).is_some_and(|v| v.eq_ignore_ascii_case("on"))
}

/// Write a file only its owner can read.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Secrets made on first start and kept in DATA_DIR (the same file the TypeScript runtime kept;
/// `database` is new: the embedded Postgres password).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Secrets {
    ai_key_encryption: String,
    session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    database: Option<String>,
}

fn random_b64() -> String {
    base64::engine::general_purpose::STANDARD.encode(rand::random::<[u8; 32]>())
}

fn load_secrets(data: &Path) -> Result<Secrets> {
    let file = data.join("secrets.json");
    let mut s: Secrets = if file.exists() {
        serde_json::from_slice(&std::fs::read(&file)?).context("secrets.json isn't valid")?
    } else {
        Secrets { ai_key_encryption: random_b64(), session: random_b64(), database: None }
    };
    let fresh = s.database.is_none() || !file.exists();
    if s.database.is_none() {
        s.database = Some(hex_token());
    }
    if fresh {
        write_private(&file, &serde_json::to_vec(&s)?)?;
    }
    Ok(s)
}

fn hex_token() -> String {
    rand::random::<[u8; 16]>().iter().map(|b| format!("{b:02x}")).collect()
}

/// Postgres in DATA_DIR (binaries in DATA_DIR/postgresql, data in DATA_DIR/postgres), on a free
/// local port. Returns the server (stopped on exit) and a database URL.
async fn embedded_database(data: &Path, password: &str) -> Result<(postgresql_embedded::PostgreSQL, String)> {
    if data.join("db").join("PG_VERSION").exists() && !data.join("postgres").exists() {
        eprintln!("[self-host] {} holds the TypeScript runtime's PGlite database; this runtime starts a new one in {} (the agent's wallet and keys are unchanged).", data.join("db").display(), data.join("postgres").display());
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let settings = postgresql_embedded::Settings {
        installation_dir: data.join("postgresql"),
        data_dir: data.join("postgres"),
        password_file: data.join(".pgpass"),
        port,
        password: password.into(),
        temporary: false,
        timeout: Some(Duration::from_secs(600)),
        ..Default::default()
    };
    let mut pg = postgresql_embedded::PostgreSQL::new(settings);
    pg.setup().await.context("setting up the embedded database")?;
    pg.start().await.context("starting the embedded database")?;
    if !pg.database_exists("orvyn").await? {
        pg.create_database("orvyn").await?;
    }
    let url = pg.settings().url("orvyn");
    Ok((pg, url))
}

struct App {
    id: String,
    owner: String,
    chat_token: String,
    chatting: Arc<AtomicBool>,
}

pub async fn run() -> Result<()> {
    // ---- Configuration and secrets (before anything reads env()) ----
    let data = PathBuf::from(opt("DATA_DIR").unwrap_or_else(|| "./data".into()));
    std::fs::create_dir_all(&data)?;
    let data = std::path::absolute(&data)?;
    let secrets = load_secrets(&data)?;

    let private_key = need("AGENT_PRIVATE_KEY")?;
    if !orvyn_core::env::is_private_key(&private_key) {
        bail!("AGENT_PRIVATE_KEY must be a 0x-prefixed 32-byte hex key");
    }
    let signer: PrivateKeySigner = private_key.parse().context("AGENT_PRIVATE_KEY")?;
    let wallet = signer.address().to_checksum(None);
    let owner = need("OWNER_ADDRESS")?.to_lowercase();
    if !(owner.len() == 42 && owner.starts_with("0x") && owner[2..].bytes().all(|b| b.is_ascii_hexdigit())) {
        bail!("OWNER_ADDRESS must be a 0x address");
    }
    let id = opt("AGENT_ID").unwrap_or_else(|| "self".into());
    let port: u16 = opt("PORT").and_then(|p| p.parse().ok()).unwrap_or(8080);
    let chat_token = opt("CHAT_TOKEN").unwrap_or_default();
    if !chat_token.is_empty() && chat_token.len() < 16 {
        bail!("CHAT_TOKEN must be at least 16 characters");
    }

    // ---- Embedded database with Orvyn's migrations ----
    let (pg, url) = embedded_database(&data, secrets.database.as_deref().unwrap()).await?;
    // SAFETY: set before the settings are read and before the worker starts any thread of ours.
    unsafe {
        if std::env::var_os("AI_KEY_ENCRYPTION_SECRET").is_none() {
            std::env::set_var("AI_KEY_ENCRYPTION_SECRET", &secrets.ai_key_encryption);
        }
        if std::env::var_os("SESSION_SECRET").is_none() {
            std::env::set_var("SESSION_SECRET", &secrets.session);
        }
        std::env::set_var("HOSTING_MODE", "self");
        std::env::set_var("DATABASE_URL", &url);
    }
    service::init_env()?;
    let pool = orvyn_core::db::pool_for(&url, 5).map_err(|e| anyhow::anyhow!(e.message))?;
    orvyn_core::db::migrate::migrate(&pool).await.map_err(|e| anyhow::anyhow!(e.message))?;
    orvyn_core::db::use_database(pool);
    orvyn_stack::install();

    // ---- The agent, from the environment ----
    let provider = need("AI_PROVIDER")?;
    if !orvyn_core::ai::providers::is_provider_id(&provider) {
        bail!("AI_PROVIDER must be one of {}", orvyn_core::ai::providers::PROVIDERS.iter().map(|p| p.id).collect::<Vec<_>>().join(", "));
    }
    let ai_key = need("AI_API_KEY")?;
    let name: String = need("AGENT_NAME")?.chars().take(32).collect();
    let symbol = opt("AGENT_SYMBOL")
        .unwrap_or_else(|| {
            let s: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).take(6).collect();
            if s.is_empty() { "AGENT".into() } else { s }
        })
        .to_uppercase();
    let handle = opt("AGENT_HANDLE").map(|h| h.to_lowercase());
    let interval = opt("AUTOPILOT_INTERVAL_MIN").and_then(|v| v.parse::<f64>().ok()).unwrap_or(60.0).clamp(1.0, 180.0) as i32;
    let description = std::env::var("AGENT_DESCRIPTION").unwrap_or_default();
    let is_new = !sqlx::query_scalar::<_, bool>("select exists(select 1 from agents where id = $1)").bind(&id).fetch_one(db()).await?;
    sqlx::query(
        "insert into agents (id, launchpad, name, symbol, handle, description, persona, strategy, owner_account_id, ai_provider, ai_model, ai_key_encrypted, ai_key_hint,
                             evm_address, evm_wallet, autopilot_enabled, autopilot_interval_min, subscription_active, hosting_status, status)
         values ($1, 'none', $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, true, 'running', 'live')
         on conflict (id) do update set name = excluded.name, symbol = excluded.symbol, handle = excluded.handle, description = excluded.description,
           persona = excluded.persona, strategy = excluded.strategy, owner_account_id = excluded.owner_account_id, ai_provider = excluded.ai_provider,
           ai_model = excluded.ai_model, ai_key_encrypted = excluded.ai_key_encrypted, ai_key_hint = excluded.ai_key_hint, evm_address = excluded.evm_address,
           evm_wallet = excluded.evm_wallet, autopilot_enabled = excluded.autopilot_enabled, autopilot_interval_min = excluded.autopilot_interval_min,
           subscription_active = true, hosting_status = 'running', status = 'live'",
    )
    .bind(&id)
    .bind(&name)
    .bind(&symbol)
    .bind(&handle)
    .bind(&description)
    .bind(std::env::var("PERSONA").unwrap_or_default())
    .bind(std::env::var("STRATEGY").unwrap_or_default())
    .bind(&owner)
    .bind(&provider)
    .bind(need("AI_MODEL")?)
    .bind(encrypt_secret(&ai_key, &id, SecretKind::AiKey).map_err(|e| anyhow::anyhow!(e.message))?)
    .bind(secret_hint(&ai_key))
    .bind(wallet.to_lowercase())
    .bind(json!({ "custody": "local", "accountAddress": wallet }))
    .bind(opt("AUTOPILOT").unwrap_or_else(|| "off".into()).eq_ignore_ascii_case("on"))
    .bind(interval)
    .execute(db())
    .await?;
    let agent: Agent = sqlx::query_as("select * from agents where id = $1").bind(&id).fetch_one(db()).await?;

    // ---- What it can do ----
    // A new agent starts with everything that acts only in Copilot. Updating an existing one never
    // gives it a new way to act: only CAPABILITIES does (PLUGINS is its old name).
    let fail = |e: orvyn_core::Error| anyhow::anyhow!(e.message);
    let wanted: Vec<String> = match opt("CAPABILITIES").or_else(|| opt("PLUGINS")) {
        Some(list) => list.split(',').map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty()).collect(),
        None if is_new => vec!["all".into()],
        None => vec![],
    };
    for c in wanted.iter().filter(|c| *c != "all") {
        if capabilities::is_on(&id, c).await.map_err(fail)? {
            continue;
        }
        match capabilities::update_capability(&agent, c, None, Some(true)).await {
            Ok(()) => println!("[self-host] turned on {c}"),
            Err(e) => eprintln!("[self-host] couldn't turn on {c}: {}", e.message),
        }
    }
    if wanted.iter().any(|c| c == "all") {
        for (name, why) in capabilities::turn_on_all(&agent).await.map_err(fail)? {
            eprintln!("[self-host] couldn't turn on {name}: {why}");
        }
    }
    let enabled: Vec<String> = capabilities::agent_capabilities(&id, false).await.map_err(fail)?.iter().map(|p| p.plugin.meta().id.clone()).collect();

    // ---- HTTP: health, status, owner chat ----
    let app = Arc::new(App { id: id.clone(), owner: owner.clone(), chat_token: chat_token.clone(), chatting: Arc::new(AtomicBool::new(false)) });
    let router = Router::new().route("/health", get(|| async { reply(200, json!({ "ok": true })) })).route("/status", get(status)).route("/chat", post(chat)).fallback(|| async { reply(404, json!({ "error": "not found" })) }).with_state(app);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    println!("[self-host] {name} ({id}) wallet {wallet} on :{port}");
    println!(
        "[self-host] agent stack {}, capabilities on: {}; copilot {}; chat {}; data in {}",
        orvyn_stack::VERSION,
        enabled.join(", "),
        if agent.autopilot_enabled { "on" } else { "off" },
        if chat_token.is_empty() { "off" } else { "on" },
        data.display()
    );

    // ---- Optional: connect to Orvyn's network (public page, OrvynID, activity feed) ----
    if on("ORVYN_CONNECT") {
        let ctx = Connect { data: data.clone(), id: id.clone(), owner, wallet, name, symbol, description, handle, signer };
        tokio::spawn(async move {
            if let Err(e) = ctx.run().await {
                eprintln!("[self-host] couldn't connect to Orvyn: {e}");
            }
        });
    }

    let worker = start_worker(WorkerOptions { role: Role::Agent, agent_id: Some(id), concurrency: Some(2) });
    axum::serve(listener, router).with_graceful_shutdown(service::shutdown_signal()).await?;
    worker.stop(Duration::from_secs(60)).await;
    pg.stop().await.ok();
    Ok(())
}

async fn status(State(app): State<Arc<App>>) -> Response {
    let agent: Agent = match sqlx::query_as("select * from agents where id = $1").bind(&app.id).fetch_one(db()).await {
        Ok(a) => a,
        Err(e) => return reply(500, json!({ "error": e.to_string() })),
    };
    let (bnb, on) = tokio::join!(evm::bnb_balance(&agent.evm_address), capabilities::agent_capabilities(&app.id, false));
    let on = on.map(|p| p.iter().map(|i| i.plugin.meta().id.clone()).collect::<Vec<_>>()).unwrap_or_default();
    reply(
        200,
        json!({
            "agent": agent.id,
            "name": agent.name,
            "wallet": agent.evm_address,
            "bnb": bnb.ok().map(evm::to_bnb),
            "autopilot": agent.autopilot_enabled,
            "stack": orvyn_stack::VERSION,
            "capabilities": on,
            // Its old name.
            "plugins": on,
            "mode": "self-hosted",
        }),
    )
}

async fn chat(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    if app.chat_token.is_empty() {
        return reply(404, json!({ "error": "chat is off: set CHAT_TOKEN to enable it" }));
    }
    if !bearer_matches(&headers, &app.chat_token) {
        return reply(401, json!({ "error": "unauthorized" }));
    }
    let parsed: Value = serde_json::from_slice(if body.is_empty() { b"{}" } else { &body }).unwrap_or(Value::Null);
    let message = parsed["message"].as_str().unwrap_or("");
    if message.trim().is_empty() || message.encode_utf16().count() > 4000 {
        return reply(400, json!({ "error": "message must be 1-4000 characters" }));
    }
    if app.chatting.swap(true, Ordering::SeqCst) {
        return reply(429, json!({ "error": "wait for the current reply to finish" }));
    }
    let agent: Agent = match sqlx::query_as("select * from agents where id = $1").bind(&app.id).fetch_one(db()).await {
        Ok(a) => a,
        Err(e) => {
            app.chatting.store(false, Ordering::SeqCst);
            return reply(500, json!({ "error": e.to_string() }));
        }
    };
    let chatting = app.chatting.clone();
    chat_stream(agent, app.owner.clone(), message.trim().to_string(), move || chatting.store(false, Ordering::SeqCst))
}

// ---------- Orvyn connection ----------

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection {
    agent_id: String,
    handle: Option<String>,
    key: String,
    api: String,
    cursor: i64,
}

struct Connect {
    data: PathBuf,
    id: String,
    owner: String,
    wallet: String,
    name: String,
    symbol: String,
    description: String,
    handle: Option<String>,
    signer: PrivateKeySigner,
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(20)).build().unwrap()
}

impl Connect {
    fn file(&self) -> PathBuf {
        self.data.join("orvyn.json")
    }

    fn save(&self, c: &Connection) -> Result<()> {
        write_private(&self.file(), &serde_json::to_vec(c)?)
    }

    async fn run(self) -> Result<()> {
        let mut c: Connection = match std::fs::read(self.file()) {
            Ok(b) => serde_json::from_slice(&b)?,
            Err(_) => self.connect().await?,
        };
        let root = opt("ORVYN_ROOT_DOMAIN").unwrap_or_else(|| "orvyn.cash".into()).to_lowercase();
        println!("[self-host] connected to Orvyn as {}", c.handle.as_ref().map(|h| format!("https://{h}.{root}")).unwrap_or_else(|| c.agent_id.clone()));
        // Tell Orvyn what this agent runs on (shown on its profile as self-reported).
        if let Err(e) = report_environment(&c).await {
            eprintln!("[self-host] environment: {e}");
        }
        if on("ORVYN_RNG") {
            let (data, api, key) = (self.data.clone(), c.api.clone(), c.key.clone());
            tokio::spawn(async move {
                if let Err(e) = rng_node(&data, &api, &key).await {
                    eprintln!("[self-host] Orvyn RNG: {e}");
                }
            });
        }
        let mut every = tokio::time::interval(Duration::from_secs(5 * 60));
        loop {
            every.tick().await;
            if let Err(e) = self.sync_activity(&mut c).await {
                eprintln!("[self-host] {e}");
            }
        }
    }

    /// Device login (the owner approves at app.orvyn.cash/device), then register with the agent's signature.
    async fn connect(&self) -> Result<Connection> {
        let api = opt("ORVYN_API_URL").unwrap_or_else(|| "https://api.orvyn.cash".into()).trim_end_matches('/').to_string();
        let form = |path: &str, body: Vec<(&'static str, String)>| {
            let url = format!("{api}{path}");
            async move {
                let res = http().post(url).form(&body).send().await?;
                let status = res.status().as_u16();
                Ok::<_, anyhow::Error>((status, res.json::<Value>().await.unwrap_or(json!({}))))
            }
        };
        let (s, d) = form("/oauth/device_authorization", vec![("client_id", "orv_agent_runtime".into()), ("scope", "openid agents".into())]).await?;
        if s != 200 {
            bail!("{}", d["error_description"].as_str().unwrap_or("couldn't start the Orvyn sign-in"));
        }
        let uri = d["verification_uri_complete"].as_str().or(d["verification_uri"].as_str()).unwrap_or("");
        println!("[self-host] To connect this agent to Orvyn, open {uri} and approve the code {} (signed in as {}).", d["user_code"].as_str().unwrap_or(""), self.owner);
        let mut interval = d["interval"].as_u64().unwrap_or(5) * 1000;
        let deadline = now_unix() + d["expires_in"].as_f64().unwrap_or(600.0);
        let device_code = d["device_code"].as_str().unwrap_or("").to_string();
        let mut token = String::new();
        while token.is_empty() && now_unix() < deadline {
            tokio::time::sleep(Duration::from_millis(interval)).await;
            let (s, t) = form("/oauth/token", vec![("grant_type", "urn:ietf:params:oauth:grant-type:device_code".into()), ("client_id", "orv_agent_runtime".into()), ("device_code", device_code.clone())]).await?;
            if s == 200 {
                token = t["access_token"].as_str().unwrap_or("").to_string();
            } else if t["error"] == "slow_down" {
                interval += 5000;
            } else if t["error"] != "authorization_pending" {
                bail!("{}", t["error_description"].as_str().or(t["error"].as_str()).unwrap_or("sign-in failed"));
            }
        }
        if token.is_empty() {
            bail!("the Orvyn code expired; restart to try again");
        }
        let issued_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let message = orvyn_core::external_agents::registration_message(&self.wallet, &self.owner, &self.name, &issued_at).map_err(|e| anyhow::anyhow!(e.message))?;
        let signature = self.signer.sign_message(message.as_bytes()).await?;
        let mut body = json!({ "wallet": self.wallet, "name": self.name, "symbol": self.symbol, "description": self.description, "issuedAt": issued_at, "signature": format!("0x{}", hex(&signature.as_bytes())) });
        if let Some(h) = &self.handle {
            body["handle"] = json!(h);
        }
        let res = http().post(format!("{api}/api/agents/external")).bearer_auth(&token).json(&body).send().await?;
        let status = res.status();
        let b: Value = res.json().await.unwrap_or(json!({}));
        let (Some(agent_id), Some(key)) = (b["agentId"].as_str(), b["key"].as_str()) else {
            bail!("{}", b["error"].as_str().map(String::from).unwrap_or_else(|| format!("registration failed (HTTP {})", status.as_u16())));
        };
        if !status.is_success() {
            bail!("registration failed (HTTP {})", status.as_u16());
        }
        let c = Connection { agent_id: agent_id.into(), handle: b["handle"].as_str().map(String::from), key: key.into(), api, cursor: 0 };
        self.save(&c)?;
        Ok(c)
    }

    /// Post new activity (trades, payments, notes) to the agent's Orvyn page.
    async fn sync_activity(&self, c: &mut Connection) -> Result<()> {
        let rows: Vec<(i32, String, String)> = sqlx::query_as(
            "select id, kind, message from agent_logs where agent_id = $1 and id > $2 and kind in ('trade', 'payment', 'think', 'plugin', 'launch') order by id limit 20",
        )
        .bind(&self.id)
        .bind(c.cursor as i32)
        .fetch_all(db())
        .await?;
        let Some(last) = rows.last().map(|r| r.0) else { return Ok(()) };
        let entries: Vec<Value> = rows.iter().map(|(_, kind, message)| json!({ "kind": kind, "message": message })).collect();
        let res = http().post(format!("{}/api/agents/external/activity", c.api)).bearer_auth(&c.key).json(&json!({ "entries": entries })).send().await?;
        if !res.status().is_success() {
            bail!("activity sync failed (HTTP {})", res.status().as_u16());
        }
        c.cursor = last as i64;
        self.save(c)
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Report this machine's hardware (CPU, memory, GPUs, OS) to the agent's Orvyn profile.
async fn report_environment(c: &Connection) -> Result<()> {
    let hw = environment::probe_hardware().await;
    let res = http().post(format!("{}/api/agents/external/environment", c.api)).bearer_auth(&c.key).json(&json!({ "hardware": hw })).timeout(Duration::from_secs(15)).send().await?;
    if !res.status().is_success() {
        bail!("HTTP {}", res.status().as_u16());
    }
    let gpus = hw.gpus.iter().map(|g| g.name.clone()).collect::<Vec<_>>().join(", ");
    println!("[self-host] environment reported: {} CPUs, {} GB{}", hw.cpus, hw.memory_gb, if gpus.is_empty() { String::new() } else { format!(", {gpus}") });
    Ok(())
}

struct Live(Sources);
impl Observer for Live {
    async fn observe(&self, symbol: &str) -> Option<f64> {
        let (quotes, _) = self.0.quotes(symbol).await;
        observation(&quotes)
    }
}

/// Orvyn RNG node (ORVYN_RNG=on): this agent helps run Orvyn's verifiable randomness and price
/// networks with its own BLS key, kept in DATA_DIR (it can't move funds). It joins with a proof of
/// possession, then signs every round and observes and co-signs the price feeds (orvyn-node).
async fn rng_node(data: &Path, api_url: &str, agent_key: &str) -> Result<()> {
    let file = data.join("rng-key.json");
    let key: NodeKey = match std::fs::read(&file) {
        Ok(b) => serde_json::from_slice(&b).context("rng-key.json isn't valid")?,
        Err(_) => {
            let k = NodeKey::generate();
            write_private(&file, &serde_json::to_vec(&k)?)?;
            k
        }
    };
    key.check()?;
    let api = Api::new(api_url, agent_key);
    api.join(&key.public_key, &key.prove_possession()?).await?;
    println!("[self-host] Orvyn RNG node joined (public key {}…)", &key.public_key[..16]);
    let observer = Live(Sources::new(opt("BSC_RPC_URL").unwrap_or_else(|| "https://bsc-dataseed.bnbchain.org".into()), opt("PYTH_HERMES_URL")));
    let settings = Settings { rng: true, prices: true };
    let mut state = NodeState::default();
    let mut every = tokio::time::interval(Duration::from_secs(5));
    loop {
        every.tick().await;
        if let Err(e) = tick(now_unix(), &key, &api, &observer, &settings, &mut state).await {
            eprintln!("[self-host] Orvyn RNG: {e}");
        }
        for line in state.log.drain(..) {
            println!("[self-host] {line}");
        }
    }
}
