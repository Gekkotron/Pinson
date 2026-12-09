# Pinson in Docker, for a Linux host such as the one running nidoo-sound.
# See "Run on Linux with Docker" in README.md. compose.yml builds and runs it.

FROM rust:1.99.1-trixie AS build
# aws-lc-sys (rustls' crypto) may want cmake.
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
# The commit shown on the Health page; .git is not copied, so update.sh passes it
# (through compose.yml). Empty shows "dev".
ARG GIT_SHA=
# This computer needs the host's sound card, which a container usually can't reach.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    PINSON_GIT_SHA="${GIT_SHA}" cargo build --release --locked --no-default-features \
 && cp target/release/Pinson /usr/local/bin/pinson

FROM debian:trixie-slim
# yt-dlp needs a JavaScript runtime (deno) to read YouTube's player.
# Bump YT_DLP_VERSION when YouTube breaks playback: yt-dlp fixes land fast.
ARG YT_DLP_VERSION=2026.10.26
ARG DENO_VERSION=2.9.8
RUN apt-get update \
 && apt-get install -y --no-install-recommends ffmpeg python3 python3-venv ca-certificates curl unzip \
 && python3 -m venv /opt/yt-dlp \
 && /opt/yt-dlp/bin/pip install --no-cache-dir "yt-dlp[default]==${YT_DLP_VERSION}" \
 && ln -s /opt/yt-dlp/bin/yt-dlp /usr/local/bin/yt-dlp \
 && curl -fsSL -o /tmp/deno.zip \
      "https://github.com/denoland/deno/releases/download/v${DENO_VERSION}/deno-$(uname -m)-unknown-linux-gnu.zip" \
 && unzip /tmp/deno.zip -d /usr/local/bin \
 && rm /tmp/deno.zip \
 && apt-get purge -y curl unzip \
 && apt-get autoremove -y \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/pinson /usr/local/bin/pinson
# pinson.db and .env live here (./data on the host).
WORKDIR /data
EXPOSE 8082
# `docker ps` shows (healthy) or (unhealthy). `pinson healthcheck` asks GET /healthz
# (curl is gone from the image). The restart itself comes from Pinson: it exits after
# 3 failed checks in a row, and compose.yml's restart policy starts it again.
HEALTHCHECK --interval=30s --timeout=10s --start-period=60s --retries=3 \
    CMD ["pinson", "healthcheck"]
CMD ["pinson"]
