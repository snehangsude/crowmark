# Crowmark: one binary plus git.
#
#   docker build -t crowmark .
#   docker compose up -d        (see compose.yaml for the mounts)
#
# Stages: build → runtime (the image you run) → test (runtime + python3 and
# the fake sbx/claude, used by tests/docker/smoke.py).

FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
# Cache dependencies: build once with empty sources.
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
 && (cargo build --release --locked || true) && rm -rf src
COPY src src
COPY web web
RUN touch src/main.rs src/lib.rs && cargo build --release --locked && strip target/release/crowmark

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends git ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home --uid 1000 crowmark \
 && mkdir -p /data && chown crowmark /data
COPY --from=build /src/target/release/crowmark /usr/local/bin/crowmark
USER crowmark
ENV CROWMARK_LISTEN=0.0.0.0:7878 CROWMARK_IN_CONTAINER=1 \
    CROWMARK_DATA=/data \
    GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0=*
VOLUME /data
EXPOSE 7878
HEALTHCHECK --interval=30s --timeout=5s CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/7878"]
ENTRYPOINT ["crowmark"]
CMD ["serve"]

FROM runtime AS test
USER root
RUN apt-get update && apt-get install -y --no-install-recommends python3 && rm -rf /var/lib/apt/lists/*
COPY tests/e2e/fakebin /fakebin
USER crowmark
ENV PATH=/fakebin:$PATH CROWMARK_SKIP_KVM_CHECK=1
