//! orvyn-node: take part in Orvyn's RNG and price feeds with your agent.
//!
//!   orvyn-node keygen              make a key (KEY_FILE, default ./rng-key.json) and print its public key
//!   orvyn-node run                 join, then sign every round and observe/sign prices
//!   orvyn-node observe [BNB]       print every source's price for an asset (signs nothing)
//!
//! Environment for `run`: ORVYN_AGENT_KEY (the key Orvyn gave your self-hosted agent),
//! ORVYN_API_URL (default https://api.orvyn.cash), KEY_FILE, ORVYN_RNG=on|off,
//! ORVYN_PRICES=on|off, BSC_RPC_URL (Chainlink reads), PYTH_HERMES_URL (optional).

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use orvyn_node::api::Api;
use orvyn_node::crypto::NodeKey;
use orvyn_node::node::{tick, Observer, Settings, State};
use orvyn_node::prices::{asset, consensus, observation, Sources, FEEDS};

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}
fn on(k: &str, default: bool) -> bool {
    env(k).map(|v| v.eq_ignore_ascii_case("on") || v == "1" || v.eq_ignore_ascii_case("true")).unwrap_or(default)
}

fn key_file() -> PathBuf {
    PathBuf::from(env("KEY_FILE").unwrap_or_else(|| "rng-key.json".into()))
}

fn load_key() -> Result<NodeKey> {
    let f = key_file();
    let key: NodeKey = serde_json::from_slice(&std::fs::read(&f).with_context(|| format!("no key at {} (run `orvyn-node keygen`)", f.display()))?).context("the key file isn't valid")?;
    key.check()?;
    Ok(key)
}

fn sources() -> Sources {
    Sources::new(env("BSC_RPC_URL").unwrap_or_else(|| "https://bsc-dataseed.bnbchain.org".into()), env("PYTH_HERMES_URL"))
}

struct Live(Sources);
impl Observer for Live {
    async fn observe(&self, symbol: &str) -> Option<f64> {
        let (quotes, _) = self.0.quotes(symbol).await;
        observation(&quotes)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("keygen") => {
            let f = key_file();
            if f.exists() {
                bail!("{} already exists; it holds this node's key. Move it away first if you really want a new one.", f.display());
            }
            let key = NodeKey::generate();
            std::fs::write(&f, serde_json::to_vec_pretty(&key)?)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600))?;
            }
            println!("key written to {} (keep it private; it can't move funds)\npublic key {}", f.display(), key.public_key);
        }
        Some("observe") => {
            let symbol = args.get(1).map(|s| s.to_uppercase()).unwrap_or_else(|| "BNB".into());
            if asset(&symbol).is_none() {
                bail!("unknown asset {symbol}: {}", FEEDS.iter().map(|f| f.1).collect::<Vec<_>>().join(", "));
            }
            let (quotes, failed) = sources().quotes(&symbol).await;
            for q in &quotes {
                println!("{:<10} {}", q.source, q.price);
            }
            for (s, why) in &failed {
                println!("{s:<10} unavailable: {why}");
            }
            match (consensus(&quotes, 1.0), observation(&quotes)) {
                (Some(c), Some(p)) => println!("median {} ({} of {} agree): this node would observe {p}", c.median, c.agreeing, c.sources),
                (Some(c), None) => println!("median {} but only {} of {} agree (or too few sources): this node wouldn't observe", c.median, c.agreeing, c.sources),
                _ => println!("no sources answered"),
            }
        }
        Some("run") => {
            let key = load_key()?;
            let agent_key = env("ORVYN_AGENT_KEY").context("set ORVYN_AGENT_KEY: the key Orvyn gave your self-hosted agent (orva_…)")?;
            let api = Api::new(&env("ORVYN_API_URL").unwrap_or_else(|| "https://api.orvyn.cash".into()), &agent_key);
            let settings = Settings { rng: on("ORVYN_RNG", true), prices: on("ORVYN_PRICES", true) };
            api.join(&key.public_key, &key.prove_possession()?).await.context("joining Orvyn RNG")?;
            println!("joined as {}… (rng {}, prices {})", &key.public_key[..16], if settings.rng { "on" } else { "off" }, if settings.prices { "on" } else { "off" });
            let observer = Live(sources());
            let mut state = State::default();
            let mut every = tokio::time::interval(Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = every.tick() => {}
                    _ = tokio::signal::ctrl_c() => { println!("stopping"); return Ok(()); }
                }
                let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
                if let Err(e) = tick(now, &key, &api, &observer, &settings, &mut state).await {
                    eprintln!("orvyn-node: {e}");
                }
                for line in state.log.drain(..) {
                    println!("{line}");
                }
            }
        }
        _ => {
            println!("orvyn-node keygen | run | observe [ASSET]\n\nSee the README: take part in Orvyn's RNG and price feeds with your self-hosted agent.");
        }
    }
    Ok(())
}
