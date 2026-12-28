# syntax=docker/dockerfile:1
#
# FileTagSystem: the API server, the web UI and the scanner CLI as fully
# static (musl) binaries, on Debian with ffmpeg and GPU drivers to convert
# videos browsers cannot play (§9.9), and for thumbnails of videos (§9.8). Our
# programs need nothing of Debian: TLS roots are compiled in (rustls +
# webpki-roots) and every timestamp is UTC. But ffmpeg brings a shell, a libc
# and many packages, and their security updates only arrive with a new image.
# Build:   docker build -t filetag .
#          Again later, with the current packages:
#          docker build --pull --build-arg APT_STAMP=$(date +%F) -t filetag .
# Run:     see docker-compose.yml (mount your library read-only).
#
# Small, on an empty base with nothing to patch, but without ffmpeg:
#          docker build --build-arg BASE=scratch -t filetag:small .
#
# The server and the web UI compile in parallel stages, which overlaps the
# single-threaded fat-LTO link with the WASM build (4 cores: 334 s → 276 s).
# Base images are pinned by digest; Dependabot (docker ecosystem) bumps them.

# What the final image is built on: the `ffmpeg` stage below, or `scratch`.
ARG BASE=ffmpeg

# ── toolchain ─────────────────────────────────────────────────────────────────
FROM rust:1-trixie@sha256:d8efef4176c256ac3b3a94cb964ce570e37906df5a818b4e8a0993a886b5932f AS toolchain
RUN apt-get update \
 && apt-get install -y --no-install-recommends musl-tools \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add wasm32-unknown-unknown "$(uname -m)-unknown-linux-musl"
WORKDIR /src

# ── server + scanner (static musl) ────────────────────────────────────────────
FROM toolchain AS server
# Release profile overrides. The defaults match Cargo.toml (what ships); CI
# passes cheaper values on pull requests, where only "does it build" matters
# (CARGO_PROFILE_RELEASE_LTO=false, CODEGEN_UNITS=16).
ARG CARGO_PROFILE_RELEASE_LTO=fat
ARG CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
COPY . .
# Each parallel stage has its own registry cache: cargo's package lock lives in
# CARGO_HOME, outside the mount, so a shared mount races on unpacking crates.
RUN --mount=type=cache,id=cargo-registry-server,target=/usr/local/cargo/registry \
    --mount=type=cache,id=target-server,target=/src/target \
    target="$(uname -m)-unknown-linux-musl" \
 && cargo build --release --locked --target "$target" -p filetag-server -p filetag-scanner \
 && mkdir -p /out/usr/local/bin /out/etc \
 && cp "target/$target/release/filetag-server" "target/$target/release/filetag-scanner" \
       /out/usr/local/bin/ \
 && echo 'nonroot:x:65532:65532:nonroot:/nonexistent:/sbin/nologin' > /out/etc/passwd \
 && echo 'nonroot:x:65532:' > /out/etc/group \
 && mkdir -p /empty

# ── web UI (WASM, via trunk) ──────────────────────────────────────────────────
FROM toolchain AS web
ARG CARGO_PROFILE_RELEASE_LTO=fat
ARG CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
# trunk, wasm-bindgen and wasm-opt by version, each checked against its hash
# (x86-64 and ARM64). Cargo.lock: the script compares its wasm-bindgen with it.
COPY .github/install-trunk.sh Cargo.lock /tmp/trunk/
RUN cd /tmp/trunk && bash install-trunk.sh
COPY . .
# --offline: trunk fetches no programs by itself. It tells cargo the same,
# which therefore gets the crates first.
RUN --mount=type=cache,id=cargo-registry-web,target=/usr/local/cargo/registry \
    --mount=type=cache,id=target-web,target=/src/target \
    cd web && cargo fetch --locked && trunk build --release --offline \
 && mkdir -p /out/app && cp -r dist /out/app/web

# ── base: ffmpeg, VA-API drivers for Intel and AMD ────────────────────────────
# NVIDIA's are added by its container toolkit, which this variable speaks to.
# The drivers add little: ffmpeg itself depends on Mesa and LLVM. Intel's exists
# for x86 only.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS ffmpeg
# Any new value installs the packages again. Without one, a build cache may hold
# old ones for as long as the digest above stays the same.
ARG APT_STAMP=
# Error-Mode: a package list that cannot be fetched must fail the build. By
# default it is skipped with a warning, and the security updates with it.
RUN apt-get update -o APT::Update::Error-Mode=any \
 && apt-get upgrade -y \
 && apt-get install -y --no-install-recommends ffmpeg mesa-va-drivers \
      $([ "$(uname -m)" != x86_64 ] || echo intel-media-va-driver) \
 && rm -rf /var/lib/apt/lists/*
ENV NVIDIA_DRIVER_CAPABILITIES=compute,utility,video

# ── runtime ───────────────────────────────────────────────────────────────────
FROM ${BASE}
# Replaces Debian's /etc/passwd and /etc/group: only our user has a name here
# (for a root shell: docker exec -u 0).
COPY --from=server /out/ /
COPY --from=web /out/ /
# Writable dirs for the unprivileged user: data, keys, and SQLite's temp files.
COPY --from=server --chown=65532:65532 /empty /data
COPY --from=server --chown=65532:65532 /empty /keys
COPY --from=server --chmod=1777 /empty /tmp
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
# No curl in the image: the server binary probes itself.
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["/usr/local/bin/filetag-server", "healthcheck"]
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/filetag-server"]
