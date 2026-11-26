//! orvyn-node:
//! - signs exactly what Orvyn's TypeScript implementation signed (vectors.json, generated from it
//!   before it was retired; orvyn-core signs the same): the public key and its EIP-2537 encoding, round signatures,
//!   the proof of possession, price observations and reports (negative prices too);
//! - its price consensus follows the same rule as Orvyn's hosted nodes;
//! - a full round against a fake Orvyn API: it signs the round, observes every feed, signs only
//!   reports within tolerance of what it saw, and never signs a report twice.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use orvyn_node::api::Api;
use orvyn_node::crypto::{self, NodeKey, PriceKind, DST_SIGNATURE};
use orvyn_node::node::{tick, Observer, Settings, State};
use orvyn_node::prices::{consensus, observation, to_e8, Quote};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn vectors() -> Value {
    serde_json::from_str(include_str!("vectors.json")).unwrap()
}

#[test]
fn signs_exactly_what_orvyn_verifies() {
    let v = vectors();
    let s = |k: &str| v[k].as_str().unwrap().to_string();
    let key = NodeKey::from_secret(&s("secret")).unwrap();
    assert_eq!(key.public_key, s("publicKey"), "public key");
    assert_eq!(hex::encode(crypto::g2_eip2537(&key.public_key).unwrap()), s("publicKeyEip2537"), "EIP-2537 public key");
    let round = v["round"].as_u64().unwrap();
    assert_eq!(key.sign_round(round), s("roundSignature"), "round signature");
    assert_eq!(key.prove_possession().unwrap(), s("possessionProof"), "proof of possession");
    let pair = s("pair");
    assert_eq!(format!("0x{}", hex::encode(crypto::feed_id(&pair))), s("feedId"), "feed id");
    let price: i128 = s("priceE8").parse().unwrap();
    assert_eq!(hex::encode(crypto::price_message(PriceKind::Observation, &pair, round, price)), s("observationMessage"), "observation bytes");
    assert_eq!(key.sign_price(PriceKind::Observation, &pair, round, price), s("observationSignature"), "observation signature");
    assert_eq!(key.sign_price(PriceKind::Report, &pair, round, price), s("reportSignature"), "report signature");
    assert_eq!(key.sign_price(PriceKind::Report, &pair, round, -5), s("negativePriceReport"), "a negative price (int256)");
}

#[test]
fn keys() {
    let k = NodeKey::generate();
    k.check().unwrap();
    assert!(crypto::verify(&k.sign_round(7), &crypto::round_message(7), DST_SIGNATURE, &k.public_key));
    assert!(!crypto::verify(&k.sign_round(7), &crypto::round_message(8), DST_SIGNATURE, &k.public_key), "a different round");
    let mut bad = k.clone();
    bad.public_key = NodeKey::generate().public_key;
    assert!(bad.check().is_err(), "a key file whose public key isn't its secret's");
    assert!(!format!("{k:?}").contains(&k.secret), "the secret is never printed");
}

#[test]
fn price_consensus() {
    let q = |p: &[f64]| p.iter().map(|&price| Quote { source: "x", price }).collect::<Vec<_>>();
    assert_eq!(observation(&q(&[600.0, 601.0, 602.0])), Some(601.0));
    assert_eq!(observation(&q(&[600.0, 602.0])), None, "too few sources");
    assert_eq!(observation(&q(&[600.0, 700.0, 800.0, 900.0])), None, "they don't agree");
    let c = consensus(&q(&[600.0, 600.5, 601.0, 650.0]), 1.0).unwrap();
    assert_eq!((c.sources, c.agreeing), (4, 3));
    assert_eq!(observation(&q(&[0.123456789, 0.1234568, 0.12345671])), Some(0.12345679), "8 places under $1");
    assert_eq!(to_e8(612.4567), 61_245_670_000);
}

/// Orvyn's API, faked: records what the node sends; /api/price/pending returns `pending`.
async fn fake_api(pending: Value) -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
    let got: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let g = got.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let (g, pending) = (g.clone(), pending.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(at) = text.find("\r\n\r\n") else { continue };
                    let len = text.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                    if buf.len() < at + 4 + len {
                        continue;
                    }
                    let path = text.split_whitespace().nth(1).unwrap_or("").to_string();
                    let body: Value = serde_json::from_str(&text[at + 4..at + 4 + len]).unwrap_or(Value::Null);
                    let reply = if path == "/api/price/pending" { serde_json::json!({ "reports": pending }) } else { serde_json::json!({ "ok": true }) };
                    g.lock().unwrap().push((path, body));
                    let out = reply.to_string();
                    let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}", out.len()).as_bytes()).await;
                    return;
                }
            });
        }
    });
    (format!("http://{addr}"), got)
}

struct Fixed(HashMap<&'static str, f64>);
impl Observer for Fixed {
    async fn observe(&self, symbol: &str) -> Option<f64> {
        self.0.get(symbol).copied()
    }
}

#[tokio::test]
async fn a_full_round() {
    let round = 29_000_000u64;
    let start = (round * 60) as f64;
    let prices: HashMap<&'static str, f64> = [("BTC", 97000.0), ("ETH", 3500.0), ("BNB", 612.4567), ("CAKE", 2.5), ("SOL", 180.0)].into();
    // The network's reports: BNB close to ours (signed), BTC 2% off (refused), an old round (ignored).
    let pending = serde_json::json!([
        { "feed": "BNB / USD", "round": round, "price": to_e8(612.50).to_string() },
        { "feed": "BTC / USD", "round": round, "price": to_e8(97000.0 * 1.02).to_string() },
        { "feed": "ETH / USD", "round": round - 5, "price": to_e8(3500.0).to_string() },
    ]);
    let (url, got) = fake_api(pending).await;
    let api = Api::new(&url, "orva_test");
    let key = NodeKey::generate();
    let settings = Settings { rng: true, prices: true };
    let mut state = State::default();
    let observer = Fixed(prices);

    // 5 s in: sign the round, observe every feed.
    tick(start + 5.0, &key, &api, &observer, &settings, &mut state).await.unwrap();
    // 12 s in: nothing new (already signed and observed).
    tick(start + 12.0, &key, &api, &observer, &settings, &mut state).await.unwrap();
    // 35 s and 40 s in: sign reports within tolerance, once.
    tick(start + 35.0, &key, &api, &observer, &settings, &mut state).await.unwrap();
    tick(start + 40.0, &key, &api, &observer, &settings, &mut state).await.unwrap();

    let calls = got.lock().unwrap().clone();
    let of = |p: &str| calls.iter().filter(|(path, _)| path == p).map(|(_, b)| b.clone()).collect::<Vec<_>>();
    let rng = of("/api/rng/sign");
    assert_eq!(rng.len(), 1, "one round signature");
    assert!(crypto::verify(rng[0]["signature"].as_str().unwrap(), &crypto::round_message(round), DST_SIGNATURE, &key.public_key));
    let obs = of("/api/price/observe");
    assert_eq!(obs.len(), 5, "every feed observed once");
    let bnb = obs.iter().find(|o| o["feed"] == "BNB / USD").unwrap();
    assert_eq!(bnb["price"], to_e8(612.4567).to_string());
    assert!(crypto::verify(bnb["signature"].as_str().unwrap(), &crypto::price_message(PriceKind::Observation, "BNB / USD", round, to_e8(612.4567)), DST_SIGNATURE, &key.public_key));
    let signed = of("/api/price/sign");
    assert_eq!(signed.len(), 1, "only the BNB report (BTC is too far off; ETH is an old round), and only once: {signed:?}");
    assert_eq!(signed[0]["feed"], "BNB / USD");
    assert!(crypto::verify(signed[0]["signature"].as_str().unwrap(), &crypto::price_message(PriceKind::Report, "BNB / USD", round, to_e8(612.50)), DST_SIGNATURE, &key.public_key));
    assert!(state.log.iter().any(|l| l.contains("too far")), "{:?}", state.log);

    // 49 s in (after the cut-off): a new process wouldn't sign this round any more.
    let mut late = State::default();
    let before = got.lock().unwrap().len();
    tick(start + 49.0, &key, &api, &observer, &Settings { rng: true, prices: false }, &mut late).await.unwrap();
    assert_eq!(got.lock().unwrap().len(), before, "too late in the round to sign");
}
