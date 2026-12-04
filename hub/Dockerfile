# FVP Hub API.
# Build context: the REPO ROOT (the hub depends on crates/fvp-core), e.g.
#   docker build -f hub/Dockerfile -t fvp-hub .
# The root .dockerignore keeps the context down to hub/ and crates/.

# ---- build ----
FROM rust:1-slim-bookworm AS build
# Same layout as the repo, so hub/Cargo.toml's `path = "../crates/fvp-core"` resolves.
WORKDIR /src/hub

# Cache dependencies: build once with a stub main, then with the real source.
# fvp-core is copied whole here (small, rarely changes); a change to it only
# rebuilds from this layer on.
COPY crates/fvp-core /src/crates/fvp-core
COPY hub/Cargo.toml hub/Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs \
 && cargo build --release --locked \
 && rm -rf src

COPY hub/ ./
RUN touch src/main.rs && cargo build --release --locked

# ---- run ----
FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin fvp \
 && mkdir -p /data/profiles \
 && chown -R 10001:10001 /data
COPY --from=build /src/hub/target/release/fvp-hub /usr/local/bin/fvp-hub
USER 10001
ENV BIND_ADDR=0.0.0.0:8080 \
    PROFILE_DIR=/data/profiles
# Uploaded profiles. Mount a persistent volume here: a new named volume
# inherits the uid-10001 ownership above; a bind-mounted host folder must be
# chowned to 10001 by hand. The hub refuses to start if it can't write here.
VOLUME ["/data"]
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 CMD ["fvp-hub", "healthcheck"]
CMD ["fvp-hub"]
