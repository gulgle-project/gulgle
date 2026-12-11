# gulgle sync server

Syncs custom bangs and settings between the web app, the extension and the iOS
app, with GitHub login. Rust (axum) on MongoDB. Production runs the image built
by `.github/workflows/build-server-image.yaml`.

## Development

Needs Rust (rustup picks the version from `rust-toolchain.toml`) and Docker.

```sh
docker compose up -d --wait   # MongoDB on localhost:27017
cp .env.template .env.local   # then fill in JWT_SECRET and the GitHub app
cargo run                     # or `pnpm dev:server` from the repository root
```

Configuration comes from the environment, then `.env.local` and `.env`; see
`.env.template`. Cookies get the `Secure` attribute unless `NODE_ENV` is unset
or `development`.

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked           # needs the MongoDB from docker-compose.yaml
```

Integration tests use `MONGO_TEST_URL` if it is set, and each test creates its
own database.
