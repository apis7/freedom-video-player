# FVP Hub API.
# Build context: the REPO ROOT (so phase 3 can use crates/fvp-core), e.g.
#   docker build -f hub/Dockerfile -t fvp-hub .
# The root .dockerignore keeps the context down to hub/ and crates/.

# ---- build ----
FROM rust:1-slim-bookworm AS build
WORKDIR /src/hub

# Cache dependencies: build once with a stub main, then with the real source.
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
 && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin fvp
COPY --from=build /src/hub/target/release/fvp-hub /usr/local/bin/fvp-hub
USER 10001
ENV BIND_ADDR=0.0.0.0:8080
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 CMD ["fvp-hub", "healthcheck"]
CMD ["fvp-hub"]
