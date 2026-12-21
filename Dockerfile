# syntax=docker/dockerfile:1
#
# FileTagSystem — one image with the API server, the web UI and the scanner
# CLI. Build:   docker build -t filetag .
# Run:          see docker-compose.yml (mount your library read-only).

ARG RUST_VERSION=1
ARG TRUNK_VERSION=v0.22.2

# ── build ─────────────────────────────────────────────────────────────────────
FROM rust:${RUST_VERSION}-bookworm AS build
ARG TRUNK_VERSION
RUN rustup target add wasm32-unknown-unknown \
 && if [ "$(uname -m)" = "x86_64" ]; then \
      curl -sSfL "https://github.com/trunk-rs/trunk/releases/download/${TRUNK_VERSION}/trunk-x86_64-unknown-linux-gnu.tar.gz" \
        | tar -xz -C /usr/local/bin trunk; \
    else \
      cargo install --locked trunk; \
    fi
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p filetag-server -p filetag-scanner \
 && (cd web && trunk build --release) \
 && mkdir -p /out/empty \
 && cp target/release/filetag-server target/release/filetag-scanner /out/ \
 && cp -r web/dist /out/web

# ── runtime ───────────────────────────────────────────────────────────────────
# Distroless: glibc + CA certificates + tzdata, no shell or package manager,
# runs as the unprivileged "nonroot" user (uid 65532).
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /out/filetag-server /out/filetag-scanner /usr/local/bin/
COPY --from=build /out/web /app/web
COPY --from=build --chown=65532:65532 /out/empty /data
COPY --from=build --chown=65532:65532 /out/empty /keys

# Keys live in their own volume, outside the data directory (§7.2). Prefer
# injecting APP_MASTER_KEY; otherwise one is generated into /keys on first run.
ENV HTTP_ADDR=0.0.0.0:8080 \
    DATA_DIR=/data \
    APP_KEYFILE=/keys/filetag-master.key \
    WEB_DIST=/app/web \
    RUST_LOG=info
VOLUME ["/data", "/keys"]
EXPOSE 8080
# Liveness: GET /api/health (no shell in the image; use an HTTP probe).
ENTRYPOINT ["/usr/local/bin/filetag-server"]
