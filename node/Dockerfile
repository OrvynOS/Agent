# orvyn-node. Build from the repository root:
#   docker build -f node/Dockerfile -t orvyn-node .
#   docker run -e ORVYN_AGENT_KEY=orva_... -v orvyn-node:/data orvyn-node
# The key lives in the /data volume (made on first start); keep that volume private.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p orvyn-node

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/orvyn-node /usr/local/bin/orvyn-node
RUN useradd --create-home node && mkdir -p /data && chown node /data
USER node
WORKDIR /data
ENV KEY_FILE=/data/rng-key.json
VOLUME /data
CMD ["/bin/sh", "-c", "[ -f \"$KEY_FILE\" ] || orvyn-node keygen; exec orvyn-node run"]
