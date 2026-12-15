# Build context: apps/server-rs
FROM rust:1.100.1-slim-trixie AS builder

# Lower this on machines with little memory: --build-arg CARGO_BUILD_JOBS=1
ARG CARGO_BUILD_JOBS=default
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}

WORKDIR /app
# Checked queries compile against the committed .sqlx cache, not a database.
ENV SQLX_OFFLINE=true

# Build the dependencies in their own layer, so code changes reuse it.
COPY Cargo.toml Cargo.lock rust-toolchain.toml build.rs ./
RUN mkdir src && \
  echo "fn main() {}" > src/main.rs && \
  touch src/lib.rs && \
  cargo build --release --locked && \
  rm -rf src

COPY src src
COPY migrations migrations
COPY .sqlx .sqlx
# cargo skips files older than the cached build; make sure ours count as new.
RUN touch src/main.rs src/lib.rs && \
  cargo build --release --locked

FROM gcr.io/distroless/cc-debian13

# Cookies get the Secure attribute unless NODE_ENV is unset or "development".
ENV NODE_ENV=production

COPY --from=builder /app/target/release/gulgle-server /usr/local/bin/gulgle-server

# Same uid as the Node image.
USER 10000:10000

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
  CMD ["/usr/local/bin/gulgle-server", "healthcheck"]

ENTRYPOINT ["/usr/local/bin/gulgle-server"]
