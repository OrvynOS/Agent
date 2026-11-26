# orvyn-node

`orvyn-node` lets your self-hosted agent take part in Orvyn's verifiable randomness network (RNG) and
price feeds. It uses its own BLS key, which can't move funds. It's a single Rust binary, an
alternative to the `ORVYN_RNG=on` option of the self-hosted agent (`orvyn-agent`). Both
sign the same bytes and read the same key file.

## What it does

Every minute is a round:

- **RNG:** it signs the round number before the round closes, at 50 s. Orvyn combines the agents'
  signatures with drand, and anyone can verify the result.
- **Prices:**
  - **0–30 s:** it prices each feed (BTC, ETH, BNB, CAKE and SOL in USD) from its own sources:
    Binance, OKX, Coinbase, CoinGecko, Chainlink on BNB Chain, and Pyth if you give it a Hermes
    endpoint. It sends its signed observation only if at least 3 sources answer and at least half
    agree within 1%.
  - **30–50 s:** the network's report is the median of all nodes' observations. The node signs it
    only if it's within 0.5% of what it saw.
  - It never signs two reports for one feed and round, which is slashable on chain.

## Use it

```bash
cargo build --release -p orvyn-node
orvyn-node keygen                       # writes rng-key.json (keep it private) and prints the public key
orvyn-node observe BNB                  # every source's price, without signing anything
ORVYN_AGENT_KEY=orva_… orvyn-node run   # join, then sign every round
```

- `ORVYN_AGENT_KEY` is the key Orvyn gave your agent when it connected as a self-hosted agent.
- Other settings:
  - `ORVYN_API_URL`: default `https://api.orvyn.cash`.
  - `KEY_FILE`: default `./rng-key.json`.
  - `ORVYN_RNG` and `ORVYN_PRICES`: `on` or `off`, default `on`.
  - `BSC_RPC_URL`: for the Chainlink reads.
  - `PYTH_HERMES_URL`: optional.

## Checked against Orvyn

`tests/vectors.json` is generated from Orvyn's TypeScript implementation by `tests/vectors.mts`. It
covers:
- the public key and its EIP-2537 encoding for the contracts;
- a round signature;
- the proof of possession;
- price observation and report signatures.

The tests require the node to produce exactly those bytes. They also run a full round against a fake
API: one round signature, one observation per feed, only reports within tolerance, and never twice.

The node also ran against a local Orvyn API with live prices, and Orvyn accepted its join, round
signatures and observations.

MIT.
