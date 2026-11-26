//! A node's own view of each price: several independent sources (exchanges, aggregators and
//! on-chain oracles), the median, and how many agree with it. The same rule as Orvyn's hosted
//! nodes (orvyn-core's price: at least 3 sources, at least half within 1% of the median).

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

/// The feeds the network reports: pair → asset.
pub const FEEDS: &[(&str, &str)] = &[("BTC / USD", "BTC"), ("ETH / USD", "ETH"), ("BNB / USD", "BNB"), ("CAKE / USD", "CAKE"), ("SOL / USD", "SOL")];

pub struct Asset {
    pub chainlink: Option<&'static str>,
    pub pyth: &'static str,
    pub binance: Option<&'static str>,
    pub okx: Option<&'static str>,
    pub coinbase: Option<&'static str>,
    pub coingecko: &'static str,
}

pub fn asset(symbol: &str) -> Option<Asset> {
    let a = |chainlink, pyth, binance, okx, coinbase, coingecko| Asset { chainlink: Some(chainlink), pyth, binance, okx, coinbase, coingecko };
    Some(match symbol {
        "BTC" => a("0x264990fbd0A4796A3E3d8E37C4d5F87a3aCa5Ebf", "Crypto.BTC/USD", Some("BTCUSDT"), Some("BTC-USDT"), Some("BTC-USD"), "bitcoin"),
        "ETH" => a("0x9ef1B8c0E4F7dc8bF5719Ea496883DC6401d5b2e", "Crypto.ETH/USD", Some("ETHUSDT"), Some("ETH-USDT"), Some("ETH-USD"), "ethereum"),
        "BNB" => a("0x0567F2323251f0Aab15c8dFb1967E4e8A7D42aeE", "Crypto.BNB/USD", Some("BNBUSDT"), Some("BNB-USDT"), None, "binancecoin"),
        "CAKE" => a("0xB6064eD41d4f67e353768aA239cA86f4F73665a1", "Crypto.CAKE/USD", Some("CAKEUSDT"), Some("CAKE-USDT"), None, "pancakeswap-token"),
        "SOL" => a("0x0E8a53DD9c13589df6382F13dA6B3Ec8F919B323", "Crypto.SOL/USD", Some("SOLUSDT"), Some("SOL-USDT"), Some("SOL-USD"), "solana"),
        _ => return None,
    })
}

#[derive(Clone, Debug)]
pub struct Quote {
    pub source: &'static str,
    pub price: f64,
}

#[derive(Debug)]
pub struct Consensus {
    pub median: f64,
    pub sources: usize,
    pub agreeing: usize,
}

/// The median, and how many quotes are within `outlier_pct` of it.
pub fn consensus(quotes: &[Quote], outlier_pct: f64) -> Option<Consensus> {
    let mut p: Vec<f64> = quotes.iter().map(|q| q.price).filter(|x| x.is_finite() && *x > 0.0).collect();
    if p.is_empty() {
        return None;
    }
    p.sort_by(f64::total_cmp);
    let mid = p.len() / 2;
    let median = if p.len() % 2 == 1 { p[mid] } else { (p[mid - 1] + p[mid]) / 2.0 };
    let agreeing = p.iter().filter(|x| ((*x - median) / median * 100.0).abs() <= outlier_pct).count();
    // Rounded like Orvyn's hosted nodes (4 decimals, 8 under $1), so honest nodes agree exactly.
    let places = if median < 1.0 { 8 } else { 4 };
    let f = 10f64.powi(places);
    Some(Consensus { median: (median * f).round() / f, sources: p.len(), agreeing })
}

/// A node's observation: the median if at least 3 sources answered and at least half agree.
pub fn observation(quotes: &[Quote]) -> Option<f64> {
    let c = consensus(quotes, 1.0)?;
    (c.sources >= 3 && c.agreeing >= c.sources.div_ceil(2)).then_some(c.median)
}

/// A USD price as an 8-decimal integer.
pub fn to_e8(usd: f64) -> i128 {
    (usd * 1e8).round() as i128
}

/// One source's price, fetched.
type Fetch<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<f64>> + Send + 'a>>;

pub struct Sources {
    http: reqwest::Client,
    /// BNB Chain JSON-RPC (Chainlink feeds).
    pub bsc_rpc: String,
    /// A Hermes endpoint you can read (Pyth's public one needs authorisation).
    pub pyth_hermes: Option<String>,
}

impl Sources {
    pub fn new(bsc_rpc: String, pyth_hermes: Option<String>) -> Sources {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(8)).user_agent("orvyn-node").build().expect("http client");
        Sources { http, bsc_rpc, pyth_hermes }
    }

    async fn json(&self, url: &str) -> Result<Value> {
        let r = self.http.get(url).header("accept", "application/json").send().await?;
        if !r.status().is_success() {
            bail!("{} {}", url.split('/').nth(2).unwrap_or(url), r.status());
        }
        Ok(r.json().await?)
    }

    /// Every source's price for `symbol` (failures are left out, with why).
    pub async fn quotes(&self, symbol: &str) -> (Vec<Quote>, Vec<(&'static str, String)>) {
        let Some(a) = asset(symbol) else { return (vec![], vec![("asset", format!("unknown asset {symbol}"))]) };
        let num = |v: &Value| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64());
        let tasks: Vec<(&'static str, Fetch<'_>)> = vec![
            ("binance", Box::pin(async move {
                let s = a.binance.ok_or_else(|| anyhow!("not listed"))?;
                num(&self.json(&format!("https://api.binance.com/api/v3/ticker/price?symbol={s}")).await?["price"]).context("no price")
            })),
            ("okx", Box::pin(async move {
                let s = a.okx.ok_or_else(|| anyhow!("not listed"))?;
                num(&self.json(&format!("https://www.okx.com/api/v5/market/ticker?instId={s}")).await?["data"][0]["last"]).context("no price")
            })),
            ("coinbase", Box::pin(async move {
                let s = a.coinbase.ok_or_else(|| anyhow!("not listed"))?;
                num(&self.json(&format!("https://api.exchange.coinbase.com/products/{s}/ticker")).await?["price"]).context("no price")
            })),
            ("coingecko", Box::pin(async move {
                num(&self.json(&format!("https://api.coingecko.com/api/v3/simple/price?ids={}&vs_currencies=usd", a.coingecko)).await?[a.coingecko]["usd"]).context("no price")
            })),
            ("chainlink", Box::pin(async move { self.chainlink(a.chainlink.ok_or_else(|| anyhow!("not listed"))?).await })),
            ("pyth", Box::pin(async move { self.pyth(a.pyth).await })),
        ];
        let names: Vec<&'static str> = tasks.iter().map(|(n, _)| *n).collect();
        let results = futures_util::future::join_all(tasks.into_iter().map(|(_, f)| f)).await;
        let (mut quotes, mut failed) = (vec![], vec![]);
        for (name, r) in names.into_iter().zip(results) {
            match r {
                Ok(p) if p.is_finite() && p > 0.0 => quotes.push(Quote { source: name, price: p }),
                Ok(_) => failed.push((name, "no price".to_string())),
                Err(e) => failed.push((name, e.to_string().chars().take(120).collect())),
            }
        }
        (quotes, failed)
    }

    /// A Chainlink aggregator on BNB Chain: latestRoundData().answer / 10^decimals().
    async fn chainlink(&self, feed: &str) -> Result<f64> {
        let call = |data: &str| serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "eth_call", "params": [{ "to": feed, "data": data }, "latest"] });
        let rpc = |body: Value| async move {
            let v: Value = self.http.post(&self.bsc_rpc).json(&body).send().await?.json().await?;
            let hexs = v["result"].as_str().ok_or_else(|| anyhow!("rpc: {}", v["error"]))?.trim_start_matches("0x").to_string();
            Ok::<Vec<u8>, anyhow::Error>(hex::decode(hexs)?)
        };
        let (dec, round) = tokio::try_join!(rpc(call("0x313ce567")), rpc(call("0xfeaf968c")))?;
        let decimals = *dec.last().context("no decimals")? as i32;
        // latestRoundData: (roundId, answer, startedAt, updatedAt, answeredInRound); answer is word 1.
        let answer = round.get(32..64).context("short answer")?;
        let value = answer[16..].iter().fold(0u128, |acc, b| (acc << 8) | *b as u128);
        Ok(value as f64 / 10f64.powi(decimals))
    }

    async fn pyth(&self, symbol: &str) -> Result<f64> {
        let Some(hermes) = &self.pyth_hermes else { bail!("needs PYTH_HERMES_URL") };
        let base = symbol.trim_start_matches("Crypto.").split('/').next().unwrap_or(symbol);
        let feeds = self.json(&format!("https://hermes.pyth.network/v2/price_feeds?query={base}&asset_type=crypto")).await?;
        let id = feeds.as_array().and_then(|a| a.iter().find(|f| f["attributes"]["symbol"] == symbol)).and_then(|f| f["id"].as_str()).context("no Pyth feed")?.to_string();
        let r = self.json(&format!("{}/v2/updates/price/latest?ids[]={id}&parsed=true", hermes.trim_end_matches('/'))).await?;
        let p = &r["parsed"][0]["price"];
        let price: f64 = p["price"].as_str().and_then(|s| s.parse().ok()).context("no price")?;
        Ok(price * 10f64.powi(p["expo"].as_i64().unwrap_or(0) as i32))
    }
}
