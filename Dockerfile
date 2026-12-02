# syntax=docker/dockerfile:1.7
FROM rust:1-bookworm AS build
WORKDIR /src
# Git dependencies (orvyn-core, orvyn-stack, orvyn-engine, orvyn-node). If they're private:
#   docker build --secret id=repo_token,env=ORVYN_REPO_TOKEN .
# (the token is used for this step only and isn't kept in the image)
COPY . .
RUN --mount=type=secret,id=repo_token \
    if [ -s /run/secrets/repo_token ]; then git config --global url."https://x-access-token:$(cat /run/secrets/repo_token)@github.com/".insteadOf "https://github.com/"; fi \
    && CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --release --bins \
    && rm -f ~/.gitconfig

# Self-hosted (the default command): your own keys, embedded Postgres in /data.
#   docker build -t orvyn-agent .
#   docker run -d --name my-agent -p 8080:8080 -v orvyn-agent-data:/data --env-file agent.env orvyn-agent
# Configuration is environment only (see README.md). Back up the /data volume: it holds the
# agent's database and the secret its AI key is encrypted with.
# Orvyn-hosted (Render, one service per agent): the orchestrator runs this image with the command
# `orvyn-agent` and AGENT_ID set.
# Binance's Agentic Wallet CLI (baw), for the Binance Agentic Wallet. Installed without its OS-keychain module
# (--ignore-scripts, and the module removed) so each agent's session stays in its own file (see
# orvyn-core's src/agentic_wallet.rs).
FROM node:24-bookworm-slim AS baw
RUN npm install --prefix /opt/baw --ignore-scripts --omit=dev --no-audit --no-fund @binance/agentic-wallet@1.12.0 \
    && rm -rf /opt/baw/node_modules/@github/keytar

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libxml2 libssl3 locales && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/orvyn-agent /usr/local/bin/orvyn-agent
COPY --from=baw /usr/local/bin/node /usr/local/bin/node
COPY --from=baw /opt/baw /opt/baw
ENV BAW_BIN=/opt/baw/node_modules/@binance/agentic-wallet/dist/index.js
RUN useradd --create-home orvyn && mkdir -p /data && chown orvyn /data
USER orvyn
ENV DATA_DIR=/data PORT=8080
VOLUME /data
EXPOSE 8080
CMD ["orvyn-agent", "self-host"]
