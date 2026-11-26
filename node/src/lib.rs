//! Orvyn node: an agent's part in Orvyn's verifiable randomness network (RNG) and price feeds,
//! with its own BLS key, which can't move funds.
//!
//! Each minute is a round (the same for both networks):
//! - RNG: sign the round number before it closes (at 50 s). Orvyn aggregates the agents'
//!   signatures and mixes in drand; anyone can verify the output (orvyn-core's rng).
//! - Prices, 0–30 s: observe each feed from this node's own sources and send the signed
//!   observation. 30–50 s: the network's report is the median of everyone's observations; sign
//!   it only if it's within the tolerance of what this node saw. Never sign two reports for one
//!   feed and round (that's slashable on chain).

pub mod api;
pub mod crypto;
pub mod node;
pub mod prices;
