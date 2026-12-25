FROM rust:1.100-bookworm AS build

WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY ui ./ui
COPY assets ./assets
COPY packs ./packs

RUN cargo build --release --locked --bin krino

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl git \
    && rm -rf /var/lib/apt/lists/*

COPY --from=build /src/target/release/krino /usr/local/bin/krino

VOLUME ["/data"]
EXPOSE 7878
ENV KRINO_BIND=0.0.0.0

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD curl -fsS http://127.0.0.1:7878/api/health || exit 1

ENTRYPOINT ["/usr/local/bin/krino"]
CMD ["serve", "--bind", "0.0.0.0", "--state", "/data", "--port", "7878"]
