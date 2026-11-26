//! The node's rounds. `tick` runs every few seconds and does what's due at that moment of the
//! round; it's driven by the clock it's given, so tests can step through a round.

use std::collections::{HashMap, HashSet};

use anyhow::Result;

use crate::api::Api;
use crate::crypto::{NodeKey, PriceKind};
use crate::prices::{to_e8, FEEDS};

pub const PERIOD: u64 = 60;
/// RNG contributions close at 50 s; the node signs before 48 s to leave time for the request.
pub const RNG_CLOSE: f64 = 50.0;
/// Prices: observe in the first 30 s (send by 25 s), sign reports between 30 and 50 s (by 48 s).
pub const OBSERVE_UNTIL: f64 = 30.0;
pub const SIGN_UNTIL: f64 = 50.0;
/// A node signs a report only within this distance (basis points) of its own observation.
pub const TOLERANCE_BPS: i128 = 50;

pub fn round_of(unix: f64) -> u64 {
    (unix / PERIOD as f64).floor() as u64
}

/// Where a node's prices come from (the real sources, or a fixed set in tests).
pub trait Observer {
    /// The node's price for an asset (BTC, ETH…), or None when its sources don't agree.
    fn observe(&self, symbol: &str) -> impl std::future::Future<Output = Option<f64>> + Send;
}

#[derive(Default)]
pub struct State {
    pub signed_round: Option<u64>,
    /// (round, pair) → this node's observed price.
    pub observed: HashMap<(u64, String), i128>,
    /// Reports signed, so never two for one feed and round.
    pub signed_reports: HashSet<(u64, String)>,
    pub log: Vec<String>,
}

pub struct Settings {
    pub rng: bool,
    pub prices: bool,
}

/// Do what's due at `now` (unix seconds).
pub async fn tick(now: f64, key: &NodeKey, api: &Api, observer: &impl Observer, settings: &Settings, state: &mut State) -> Result<()> {
    let round = round_of(now);
    let t = now - (round * PERIOD) as f64;

    if settings.rng && state.signed_round != Some(round) && t < RNG_CLOSE - 2.0 {
        api.sign_round(round, &key.sign_round(round)).await?;
        state.signed_round = Some(round);
        state.log.push(format!("rng: signed round {round}"));
    }

    if settings.prices {
        if t < OBSERVE_UNTIL - 5.0 {
            for (pair, symbol) in FEEDS {
                let k = (round, pair.to_string());
                if state.observed.contains_key(&k) {
                    continue;
                }
                let Some(usd) = observer.observe(symbol).await else {
                    state.log.push(format!("price: {pair}: sources don't agree, not observed"));
                    continue;
                };
                let price = to_e8(usd);
                api.observe(pair, round, price, &key.sign_price(PriceKind::Observation, pair, round, price)).await?;
                state.observed.insert(k, price);
                state.log.push(format!("price: observed {pair} = {usd}"));
            }
        } else if (OBSERVE_UNTIL..SIGN_UNTIL - 2.0).contains(&t) {
            for r in api.pending().await? {
                let k = (r.round, r.feed.clone());
                let Some(&own) = state.observed.get(&k) else { continue };
                if state.signed_reports.contains(&k) {
                    continue;
                }
                let Ok(report) = r.price.parse::<i128>() else { continue };
                // Only a report close to what this node saw.
                if (report - own).abs() * 10_000 > own.abs() * TOLERANCE_BPS {
                    state.log.push(format!("price: {} report {report} is too far from {own}: not signed", r.feed));
                    continue;
                }
                state.signed_reports.insert(k);
                api.sign_report(&r.feed, r.round, &r.price, &key.sign_price(PriceKind::Report, &r.feed, r.round, report)).await?;
                state.log.push(format!("price: signed the {} report for round {}", r.feed, r.round));
            }
        }
    }

    // Forget old rounds.
    state.observed.retain(|(r, _), _| *r + 2 >= round);
    state.signed_reports.retain(|(r, _)| *r + 2 >= round);
    Ok(())
}
