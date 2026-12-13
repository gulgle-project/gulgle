# gulgle sync server

Syncs custom bangs and settings between the web app, the extension and the iOS
app, with GitHub login. Rust (axum) on PostgreSQL 18 (sqlx). Production runs
the image built by `.github/workflows/build-server-image.yaml`.

## Development

Needs Rust (rustup picks the version from `rust-toolchain.toml`) and Docker.

```sh
docker compose up -d --wait   # Postgres on localhost:5432, MongoDB for the import tests
cp .env.template .env.local   # then fill in JWT_SECRET and the GitHub app
cargo run                     # or `pnpm dev:server` from the repository root
```

Configuration comes from the environment, then `.env.local` and `.env`; see
`.env.template`. Migrations in `migrations/` run at startup. Cookies always get
the `Secure` attribute, except on plain-HTTP requests when `DEV_MODE=true`.

Set `POSTGRES_PORT` for `docker compose` if port 5432 is taken, and use that
port in `DATABASE_URL`.

## Queries

Each domain keeps its SQL in a `queries` module next to its handlers
(`src/auth/queries.rs`, `src/refresh/queries.rs`, `src/settings/queries.rs`,
`src/user/queries.rs`); handlers call those functions and write no SQL
themselves. The one-time MongoDB import in `src/import.rs` keeps its own.

The queries use sqlx's checked `query!` macros. They compile against
the committed `.sqlx` cache when `SQLX_OFFLINE=true` (CI and the image build),
otherwise against `DATABASE_URL`. After adding a migration or changing a
query, regenerate the cache with
[sqlx-cli](https://crates.io/crates/sqlx-cli) and commit it:

```sh
cargo install sqlx-cli@0.9.1 --no-default-features --features postgres,rustls --locked
export DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres
sqlx migrate run
cargo sqlx prepare -- --all-targets
```

## Checks

```sh
export DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

`sqlx::test` gives each test its own migrated database on that server. The
MongoDB import tests use the compose MongoDB, or `MONGO_TEST_URL` (without a
database name).

## Moving from MongoDB

When `MONGO_IMPORT_URL` is set, the server imports that MongoDB database at
startup, before it listens: users, settings and usable refresh sessions, in
one transaction. It runs once; later starts log that it is done. See
`docs/postgres-migration.md` for the production cutover.
