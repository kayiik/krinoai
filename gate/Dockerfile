# Use the same minimum Rust version and embedded assets as the production binary.
FROM rust:1.100-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY ui ./ui
COPY assets ./assets
COPY packs ./packs
COPY examples ./examples
RUN cargo build --locked --release --bin krino --bin krino-relay --example fake_agent

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl git python3 procps \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /src/target/release/krino /src/target/release/krino-relay /usr/local/bin/
COPY --from=build /src/target/release/examples/fake_agent /usr/local/bin/fake_agent
COPY gate/gate_cli.sh gate/gate_api.py gate/container-smoke.sh ./gate/
RUN chmod +x gate/gate_cli.sh gate/container-smoke.sh
HEALTHCHECK --interval=5s --timeout=3s --retries=12 \
  CMD curl -fsS http://127.0.0.1:7891/api/health || exit 1
CMD ["krino", "serve", "--state", "/app/state", "--port", "7891", "--copilot", "/usr/local/bin/fake_agent", "--agency", "/usr/local/bin/fake_agent", "--max-agents", "3"]
