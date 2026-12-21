# syntax=docker/dockerfile:1
#
# FileTagSystem: the API server, the web UI and the scanner CLI as fully
# static (musl) binaries on an empty `scratch` base. No shell, no package
# manager, no libc and no CA bundle to patch: TLS roots are compiled in
# (rustls + webpki-roots) and every timestamp is UTC.
# Build:   docker build -t filetag .
# Run:     see docker-compose.yml (mount your library read-only).
#
# Base images are pinned by digest; Dependabot (docker ecosystem) bumps them.

ARG TRUNK_VERSION=v0.22.2

# ── build ─────────────────────────────────────────────────────────────────────
FROM rust:1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS build
ARG TRUNK_VERSION
RUN apt-get update \
 && apt-get install -y --no-install-recommends musl-tools \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add wasm32-unknown-unknown "$(uname -m)-unknown-linux-musl" \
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
    target="$(uname -m)-unknown-linux-musl" \
 && cargo build --release --locked --target "$target" -p filetag-server -p filetag-scanner \
 && (cd web && trunk build --release) \
 && mkdir -p /out/rootfs/usr/local/bin /out/rootfs/etc /out/rootfs/app \
 && cp "target/$target/release/filetag-server" "target/$target/release/filetag-scanner" \
       /out/rootfs/usr/local/bin/ \
 && cp -r web/dist /out/rootfs/app/web \
 && echo 'nonroot:x:65532:65532:nonroot:/nonexistent:/sbin/nologin' > /out/rootfs/etc/passwd \
 && echo 'nonroot:x:65532:' > /out/rootfs/etc/group \
 && mkdir -p /out/empty

# ── runtime ───────────────────────────────────────────────────────────────────
FROM scratch
COPY --from=build /out/rootfs/ /
# Writable dirs for the unprivileged user: data, keys, and SQLite's temp files.
COPY --from=build --chown=65532:65532 /out/empty /data
COPY --from=build --chown=65532:65532 /out/empty /keys
COPY --from=build --chmod=1777 /out/empty /tmp
USER 65532:65532

# Keys live in their own volume, outside the data directory (§7.2). Prefer
# injecting APP_MASTER_KEY; otherwise one is generated into /keys on first run.
ENV HTTP_ADDR=0.0.0.0:8080 \
    DATA_DIR=/data \
    APP_KEYFILE=/keys/filetag-master.key \
    WEB_DIST=/app/web \
    TMPDIR=/tmp \
    RUST_LOG=info
VOLUME ["/data", "/keys"]
EXPOSE 8080
# No shell or curl in the image: the server binary probes itself.
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["/usr/local/bin/filetag-server", "healthcheck"]
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/filetag-server"]
