# Krino — minimal deployment smoke image (final gate, gate/Dockerfile)
# Builds Krino from this checkout, runs it with disposable state, and lets
# gate/docker-run.sh exercise the API smoke against it. No real LLM calls:
# the container registers examples/fake_agent as the Copilot CLI.
FROM rust:1.100-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY examples ./examples
COPY gate ./gate
RUN cargo build --locked --release --bin krino --bin krino-relay --example fake_agent

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl python3 procps \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /src/target/release/krino /src/target/release/krino-relay /usr/local/bin/
COPY --from=build /src/target/release/examples/fake_agent /usr/local/bin/fake_agent
COPY --from=build /src/gate/gate_cli.sh /src/gate/gate_api.py /app/gate/
RUN mkdir -p /app/state /app/ws && chmod +x /app/gate/gate_cli.sh /app/gate/gate_api.py
ENV KRINO_STATE=/app/state KRINO_PORT=7891
EXPOSE 7891
HEALTHCHECK --interval=5s --timeout=3s --retries=12 \
  CMD curl -sf http://127.0.0.1:7891/api/health || exit 1
CMD ["sh", "-c", "exec krino serve --state /app/state --port 7891 --copilot /usr/local/bin/fake_agent --agency /usr/local/bin/fake_agent --max-agents 3"]
