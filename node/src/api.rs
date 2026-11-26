//! Orvyn's API for nodes: join, sign rounds, observe and sign prices (Bearer the agent's key, the
//! one Orvyn gave it when it connected as a self-hosted agent).

use std::time::Duration;

use anyhow::{bail, Result};
use serde::Deserialize;
use serde_json::{json, Value};

pub struct Api {
    base: String,
    key: String,
    http: reqwest::Client,
}

#[derive(Debug, Deserialize)]
pub struct PendingReport {
    pub feed: String,
    pub round: u64,
    pub price: String,
}

impl Api {
    pub fn new(base: &str, key: &str) -> Api {
        Api { base: base.trim_end_matches('/').to_string(), key: key.to_string(), http: reqwest::Client::builder().timeout(Duration::from_secs(15)).user_agent("orvyn-node").build().expect("http client") }
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        let r = self.http.post(format!("{}{path}", self.base)).bearer_auth(&self.key).json(&body).send().await?;
        let status = r.status();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            bail!("{path}: {}", v["error"].as_str().unwrap_or(status.as_str()));
        }
        Ok(v)
    }

    pub async fn join(&self, public_key: &str, proof: &str) -> Result<Value> {
        self.post("/api/rng/join", json!({ "publicKey": public_key, "proof": proof })).await
    }

    pub async fn sign_round(&self, round: u64, signature: &str) -> Result<Value> {
        self.post("/api/rng/sign", json!({ "round": round, "signature": signature })).await
    }

    pub async fn observe(&self, feed: &str, round: u64, price_e8: i128, signature: &str) -> Result<Value> {
        self.post("/api/price/observe", json!({ "feed": feed, "round": round, "price": price_e8.to_string(), "signature": signature })).await
    }

    pub async fn sign_report(&self, feed: &str, round: u64, price: &str, signature: &str) -> Result<Value> {
        self.post("/api/price/sign", json!({ "feed": feed, "round": round, "price": price, "signature": signature })).await
    }

    pub async fn pending(&self) -> Result<Vec<PendingReport>> {
        let r = self.http.get(format!("{}/api/price/pending", self.base)).send().await?;
        if !r.status().is_success() {
            bail!("/api/price/pending: {}", r.status());
        }
        let v: Value = r.json().await?;
        Ok(serde_json::from_value(v["reports"].clone()).unwrap_or_default())
    }
}
