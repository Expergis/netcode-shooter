# syntax=docker/dockerfile:1

# ---------- Build stage ----------
FROM rust:1-bookworm AS builder
WORKDIR /build

# Copy the workspace and build only the server binary in release mode.
COPY Cargo.toml Cargo.lock ./
COPY netcode-core ./netcode-core
COPY game-common ./game-common
COPY game-server ./game-server
COPY game-client ./game-client

RUN cargo build --release -p game-server --bin game-server

# ---------- Minimal non-root runtime ----------
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=builder /build/target/release/game-server /usr/local/bin/game-server

ENV BIND_ADDR=0.0.0.0:8128 \
    METRICS_ADDR=0.0.0.0:9128 \
    RUST_LOG=info

EXPOSE 8128 9128
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/game-server"]
