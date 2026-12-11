# Rewriting the sync server in Rust

Status: plan, nothing implemented yet. Branch: `refactor/rust-server`.

## Goal

Replace `apps/server` (TypeScript, Hono on Node 24) with a Rust service that
the web app, the extension and the iOS client can't tell apart from the old one.
Also:

- The cutover is an image swap. It keeps the same MongoDB data, the same env
  vars and the same `ghcr.io/gulgle-project/gulgle` image name.
- Sessions survive the cutover. Refresh tokens are stored in the database, not
  signed, so they keep working on either server and rollback is safe. Access
  JWTs don't carry over, because the Rust server decodes `JWT_SECRET` as base64
  (change 10). The web client renews them through `/api/auth/refresh` on the
  first 401, without the user noticing. The iOS app can't renew tokens yet,
  so its users sign in again. See [iOS client](#ios-client).
- The runtime image is small and static, with no Node runtime and no
  `node_modules`.

Not in scope for this rewrite: new features, changing the database, or
changing the web client. Known quirks are listed under
[Deliberate behaviour changes](#deliberate-behaviour-changes) and need a
decision each.

## What the current server does

There are about 600 lines of real logic. This is the complete surface the
rewrite has to match.

### HTTP API

| Method | Path                        | Auth           | Behaviour                                                                                                                                                                                                                                                                                                                                                                                                |
| ------ | --------------------------- | -------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| GET    | `/api/auth/github`          | –              | Creates a PKCE verifier. Inserts an `auth` doc (`provider`, `code_verifier`, `expectedNonce`, `auth_code` UUID, `platform` from `?platform=web\|ios`, default `web`). Sets the `sso-auth-code` cookie (Lax) and returns a 302 to GitHub with `scope=user`.                                                                                                                                               |
| GET    | `/api/auth/github/callback` | cookie         | Looks up the `auth` doc by cookie, exchanges `code` and `code_verifier` at GitHub, fetches `/user`, then upserts the user. Matches `externalId` as a string **or** as a legacy number. Issues a JWT and a refresh token, sets the refresh cookie and clears the auth cookie. Then it redirects: `web` → `${BASE_FRONTEND_URL}/#/auth/success`; `ios` → `gulgle://auth/callback#token=…&refresh_token=…`. |
| POST   | `/api/auth/refresh`         | cookie or body | Reads the refresh token from the `gulgle-refresh` cookie, or from a JSON body `{refreshToken}` (native clients). Rotates it and returns `{accessToken}` for cookie callers, or `{accessToken, refreshToken}` for body callers. Always sets the cookie. Returns 401 and clears the cookie on failure.                                                                                                     |
| POST   | `/api/auth/logout`          | cookie         | Revokes the family and clears the cookie. Always returns 204, even if the DB fails.                                                                                                                                                                                                                                                                                                                      |
| GET    | `/api/user/v1.0/current`    | Bearer         | Returns `{displayName, email?}`.                                                                                                                                                                                                                                                                                                                                                                         |
| DELETE | `/api/user/v1.0/current`    | Bearer         | Deletes the user first, then the refresh families, their tokens and the settings. Returns 204, or 400 if the id is not an ObjectId.                                                                                                                                                                                                                                                                      |
| GET    | `/api/settings/v1.0`        | Bearer         | Returns 401 if the user no longer exists. Creates default settings if they're missing. Returns `{customBangs, defaultBang, lastModified}`.                                                                                                                                                                                                                                                               |
| PUT    | `/api/settings/v1.0`        | Bearer         | Validates the body. Returns 401 if the user is gone. Inserts if missing, returns **409** if `stored.lastModified > body.lastModified`, otherwise replaces. Returns the DTO.                                                                                                                                                                                                                              |

Cross-cutting behaviour:

- **Bearer auth middleware.** A missing `Authorization` header gets a
  **302 to `/login`**. A non-Bearer header, a bad signature, an expired token
  or a missing `userId` claim gets 401.
- **CORS.** The only allowed origin is `BASE_FRONTEND_URL`'s origin, with
  credentials. Methods are `GET POST PUT DELETE OPTIONS`. Headers are
  `Content-Type, Authorization`.
- **Errors.** Unknown routes return `404 "Not Found"`. Unhandled errors return
  `500 "Internal Server Error"`. That includes Zod validation errors on PUT.
- **Logging.** One line per request (`METHOD path`).
- **Shutdown.** On SIGINT or SIGTERM the server drains connections and gives up
  after 3s.
- **Startup.** The refresh-session indexes are created before the server
  listens.

### Cookies (exact attributes matter)

- `gulgle-refresh=<token>; HttpOnly; Path=/api/auth; Max-Age=2592000; SameSite=Strict[; Secure]`
- `sso-auth-code=<uuid>; HttpOnly; Path=/; SameSite=Lax[; Secure]`. This one
  has to be Lax; the reason is in the comment in `auth.ts`.
- `Secure` is left out only when `NODE_ENV` is unset or `development` **and**
  the request isn't HTTPS. The request counts as HTTPS if the URL scheme is
  https or the first `X-Forwarded-Proto` value is `https`.

### Tokens

- **Access token.** HS256 JWT with claims `{userId, iat, exp}` and a 15-minute
  TTL. Today the key is the raw UTF-8 bytes of `JWT_SECRET` (`jsonwebtoken`
  v9 calls `createSecretKey(Buffer.from(secret))`). It is **not**
  base64-decoded, even though `.env.template` describes it as base64. The Rust
  server changes this (change 10).
- **Refresh token.** Its format is `<uuid-v4 selector>.<base64url(32 random bytes)>`.
  The DB stores `sha256_hex(whole token string)` and never the token itself.
  A family expires 30 days after login, and rotation does not extend that.
- **Rotation.** A compare-and-set via `findOneAndUpdate` on the family's
  `current.{selector,tokenHash}`, filtered on not revoked and not expired.
  When the CAS fails for a token that exists, that's a replay, and the whole
  family gets revoked. This needs no transactions, so it works on a standalone
  Mongo.

### MongoDB collections

| Collection           | Shape                                                                                       | Indexes                                                          |
| -------------------- | ------------------------------------------------------------------------------------------- | ---------------------------------------------------------------- |
| `user`               | `_id: ObjectId, provider, externalId: string \| number (legacy), displayName?, email?`      | none                                                             |
| `settings`           | `_id, userId: string (hex ObjectId), customBangs[], defaultBang?, lastModified: Date`       | none                                                             |
| `auth`               | `_id, provider, code_verifier, expectedNonce, auth_code, platform`                          | none (**rows are never deleted**)                                |
| `refreshTokenFamily` | `familyId, userId, createdAt, expiresAt, current{selector,tokenHash,createdAt}, revokedAt?` | `familyId` unique, `current.selector` unique, TTL on `expiresAt` |
| `refreshToken`       | `selector, tokenHash, familyId, createdAt, expiresAt`                                       | `selector` unique, TTL on `expiresAt`                            |

A bang is `{t, s, u, d, ts?: string[]}`. A custom bang adds `c: true`.
`defaultBang` can be either kind or `null`.

### Configuration

`.env.local` is loaded first, then `.env`, and values already set win. The
variables are `LISTEN_HOST`, `LISTEN_PORT`, `MONGO_URL` (the database name
comes from the URL path), `BASE_URL`, `BASE_FRONTEND_URL`, `JWT_SECRET`,
`GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET` and `NODE_ENV`.

## Target design

### Stack

| Concern         | Crate                                                                    | Notes                                                                             |
| --------------- | ------------------------------------------------------------------------ | --------------------------------------------------------------------------------- |
| Runtime / HTTP  | `tokio`, `axum` 0.8, `tower-http` (`cors`, `trace`)                      | `axum::serve(...).with_graceful_shutdown`, plus a 3s hard timeout                 |
| Mongo           | `mongodb` 3.x, `bson`                                                    | Typed `Collection<T>` per model                                                   |
| Serialization   | `serde`, `serde_json`                                                    | Replaces Zod. `#[serde(deny_unknown_fields)]` only where Zod was strict           |
| JWT             | `jsonwebtoken`                                                           | `EncodingKey::from_base64_secret(JWT_SECRET)`. Config rejects keys under 32 bytes |
| OAuth           | `reqwest` (rustls), hand-rolled GitHub flow                              | About 60 lines: PKCE, `state`, token exchange, `/user`. See the note below        |
| Crypto / random | `sha2`, `rand`, `base64`, `uuid`, `hex`                                  |                                                                                   |
| Cookies         | `axum-extra` (`cookie` feature)                                          | Build `Set-Cookie` strings explicitly to keep the attribute order                 |
| Config          | `dotenvy`, plain struct loaded once at startup                           | Fails fast on missing vars (today some are only read on first use)                |
| Logging         | `tracing`, `tracing-subscriber`                                          | Replaces winston. Keeps the per-request line                                      |
| Errors          | `thiserror` for an `AppError: IntoResponse`, `anyhow` in `main`          |                                                                                   |
| Tests           | `tokio::test`, `tower::ServiceExt::oneshot`, Mongo from `docker compose` |                                                                                   |

**Why not the `oauth2` crate?** It's a close call. The crate would provide
PKCE and CSRF-token generation, plus the token request and its error parsing.
In exchange it brings a typestate client that is heavy on generics and its
own HTTP-client adapter, which ties it to a `reqwest` version. It also doesn't
cover the GitHub `/user` call, the part that needs the most care. Generating
PKCE and `state` takes a few lines with `rand`, `sha2` and `base64`. If the
server gets more providers, switch to `oauth2`.

### Crate layout

```
apps/server-rs/            (renamed to apps/server at cutover)
  Cargo.toml
  package.json             # thin wrapper: dev/build/test call cargo, so pnpm filters keep working
  Dockerfile
  src/
    main.rs                # config, tracing, index setup, router, graceful shutdown
    config.rs              # Config::from_env(), loads .env.local then .env
    error.rs               # AppError -> Response (404/401/409/500 bodies match today's)
    state.rs               # AppState { config, db, http client, refresh service }
    routes.rs              # router + CORS + request logging layer
    auth/
      jwt.rs               # create/verify access token
      extractor.rs         # `AuthUser` extractor (replaces the `authenticated()` wrapper)
      cookies.rs           # refresh / auth-code cookie builders and the Secure rule
      github.rs            # redirect + callback handlers, code exchange, /user fetch
    refresh/
      mod.rs               # RefreshTokenService, opaque token create/parse/hash
      store.rs             # trait RefreshSessionStore
      mongo.rs             # MongoRefreshSessionStore + ensure_indexes
      memory.rs            # #[cfg(test)] in-memory store (port of the TS test double)
    models/                # User, Settings, AuthEntity, Bang (serde + bson)
    handlers/
      user.rs
      settings.rs
  tests/
    api.rs                 # HTTP-level tests against the docker-compose Mongo
```

Some notes on how the TS code maps over:

- The `RequestContext` and `USER_KEY` pattern becomes an `AuthUser(ObjectId)`
  extractor that implements `FromRequestParts`. That removes the stringly-typed
  context map and the `requireData` runtime check.
- `executeQuery`, the global connection promise and `getConfig` become
  `AppState`, which is created once and shared through `State<Arc<AppState>>`.
- Dependency injection in tests uses traits. `RefreshTokenService` is generic
  over a `RefreshSessionStore`, the same seam as the TS interface. For
  `deleteUserData` it's simplest to test against a real Mongo, started with
  `docker compose up -d --wait`, rather than port the hand-written collection
  mock. Tests don't start containers themselves.
- `externalId` legacy handling: the stored field is a `Bson` value, or
  `#[serde(untagged)] enum ExternalId { Str(String), Num(i64) }`. The lookup
  keeps the `$in: [string, number]` query, and the update writes the string
  form, so legacy rows migrate when users log in.
- **Bang validation.** One `Bang` struct with `c: Option<bool>` plus a
  `CustomBang` newtype that requires `c == true`. This mirrors
  `z.union([BuiltIn, Custom])`. Zod's non-strict objects strip unknown keys
  and serde ignores them by default, so the behaviour stays the same.
- **Dates.** The DTO reads `lastModified` as an ISO string (Zod used
  `z.coerce.date()`) and writes an ISO string in the response. The model
  stores it as a BSON `DateTime`. Use `bson::DateTime` with the serde helpers,
  and keep millisecond precision so the 409 comparison doesn't flap.

### Dev workflow inside the pnpm monorepo

`apps/server-rs/package.json` stays named `gulgle-server` once it replaces the
TS app, and it keeps these scripts:

```json
{
  "scripts": {
    "dev": "cargo watch -x run",
    "build": "cargo build --release",
    "test": "cargo test",
    "typecheck": "cargo check"
  }
}
```

That way `pnpm dev`, `pnpm dev:server`, `scripts/run-apps.mjs` and
`pnpm -r typecheck` keep working without edits. Pin the toolchain in
`rust-toolchain.toml` (stable, with `rustfmt` and `clippy` components).
`vp test` at the root must stop picking up the server. That happens on its
own once the `.test.ts` files are gone.

## Phases

Each phase is a commit, or a small group of commits, on this branch. Every
phase leaves the branch green.

1. **Scaffold.** Add `apps/server-rs` with config, tracing, an empty router,
   CORS, the 404 fallback and graceful shutdown. Add `rust-toolchain.toml` and
   the pnpm wrapper `package.json`.
2. **Refresh tokens.** Port `refresh-tokens.ts` and the Mongo store. Port all
   six unit tests from `refresh-tokens.test.ts` against the in-memory store,
   including the interleaved two-instance replay test, which uses
   `tokio::join!`. Add an integration test that runs the same CAS race
   against real Mongo.
3. **JWT, cookies and the auth extractor.** Port the expired-token test from
   `authenticated.test.ts`. The missing-header case now expects 401 instead of
   302 (change 4). Test that config rejects a `JWT_SECRET` that isn't valid
   base64 or decodes to fewer than 32 bytes.
4. **User and settings handlers.** Port the three `user.test.ts` cases. Add
   settings tests for create-on-pull, insert-on-push, 409 and replace. Also
   test that a malformed body gets a 400 (change 5), and that two concurrent
   pushes with the same `lastModified` produce one 200 and one 409 (change 6).
5. **GitHub OAuth flow.** Add the redirect and the callback with `state` (change 2)
   and the `auth` doc deleted on use (change 1). Mock GitHub's token and
   `/user` endpoints with `wiremock` by making the GitHub base URLs part of
   `Config`, defaulting to the real ones. Test the iOS redirect, the legacy
   numeric `externalId` lookup, a `state` mismatch, and a replayed callback,
   which must fail because the `auth` doc is already gone.
6. **Contract test against both servers.** Write one black-box HTTP test
   suite in `apps/server-rs/tests/contract.rs`. The base URL comes from an env
   var. It covers status codes, JSON bodies, `Set-Cookie` attributes, CORS
   preflight and the redirect `Location`s. Run it against the Node server
   (`main`) and the Rust server, both on the same throwaway Mongo. Every
   difference must be either fixed or one of the approved changes below. The
   approved changes are marked as expected differences in the suite.
7. **Build and CI.**
   - **Dockerfile** (`apps/server-rs/Dockerfile`, done). amd64 only; arm64
     is no longer needed. A glibc build on `rust:1.100.1-slim-trixie` with the
     dependencies in their own layer, running on
     `gcr.io/distroless/cc-debian13` as uid 10000 like the current image, with
     `NODE_ENV=production` and a `HEALTHCHECK` using the `healthcheck`
     subcommand. About 53 MB.
   - **`build-server-image.yaml`** (done). Builds that Dockerfile for
     `linux/amd64` only, without QEMU, with the GitHub Actions build cache.
     Same image name and timestamp tag scheme.
   - **`lint.yml`.** Add a `rust-server` job that starts MongoDB with
     `docker compose up -d --wait` and runs `cargo fmt --check`,
     `cargo clippy -D warnings` and `cargo test`, with the toolchain and cache
     from `actions-rust-lang/setup-rust-toolchain`. Remove the server from the
     Node build job at cutover.
8. **Cutover** (done, in its own PR after the deploy). Deleted `apps/server`;
   the Rust server stays in `apps/server-rs`, with a `package.json` that keeps
   `pnpm dev:server` and `pnpm build:server` working.
9. **Deploy.** Steps before switching:
   - Confirm the production `JWT_SECRET` is valid base64 that decodes to at
     least 32 bytes. If it isn't, replace it with `openssl rand -base64 32`.
   - Check that `settings` has no duplicate `userId`s, so the unique index can
     be built.

   Then point the gulgle-sync stack on the Netcup Doco-CD VPS at the new image
   tag. The env and Mongo stay the same. Smoke test web login, refresh, sync,
   logout and iOS login. Rollback means going back to the previous tag. Refresh
   tokens work on both servers. Access tokens fail once and the client renews
   them, so nobody gets logged out either way. Old servers ignore the new
   `createdAt` field and index, so rolling back is safe.

## Deliberate behaviour changes

These are quirks or bugs in the current server. All ten changes are approved.
Everything not listed here keeps today's behaviour.

| #   | Today                                                                                                                                                      | Rust server                                                                                                                                                                                                                                                                                                                                                                                 |
| --- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1   | `auth` docs are never deleted. The collection grows by one row on every login attempt.                                                                     | The callback deletes the doc with `findOneAndDelete({auth_code})`, so each login flow works once. New docs get `createdAt` and a 10-minute TTL index for abandoned flows. On startup, `deleteMany({createdAt: {$exists: false}})` clears old rows. It's idempotent, and a login in progress during the deploy just has to restart.                                                          |
| 2   | There's no OAuth `state` parameter. PKCE limits the damage, but the flow isn't bound to a `state`.                                                         | Send `state = auth_code` in the GitHub redirect. The callback rejects the request with 400 unless `state` equals the `sso-auth-code` cookie, compared in constant time. iOS uses the same cookie today, so it needs no changes.                                                                                                                                                             |
| 4   | A missing `Authorization` header returns a 302 to `/login` on the **API** host, where that path is a 404.                                                  | Return 401, the same as every other auth failure. The web client then refreshes through the cookie (`authenticatedFetch`), which is better than the 404 it gets today.                                                                                                                                                                                                                      |
| 5   | An invalid PUT body returns 500 (the ZodError reaches `onError`).                                                                                          | Return 400 with a short message. Bad JSON, a missing field and a wrong type all get the same answer. The axum `Json` rejection is mapped through `AppError` so the response body stays plain text.                                                                                                                                                                                          |
| 6   | The settings 409 check is read-then-write and not atomic, so two concurrent pushes can both pass.                                                          | Use one conditional `findOneAndUpdate({userId, lastModified: {$lte: body.lastModified}}, $set)`. If nothing matches and a doc exists, return 409. If no doc exists, insert, and treat a duplicate-key error as 409. Add a unique index on `settings.userId`. Check production for duplicates first (phase 9).                                                                               |
| 3   | A random `nonce` is always generated, because `supportsPKCE()` is false for hand-written metadata. It's sent to GitHub's token endpoint, which ignores it. | Drop the nonce. GitHub OAuth isn't OIDC. Stop writing `expectedNonce`. Old `auth` docs that still have it are cleared at startup (change 1).                                                                                                                                                                                                                                                |
| 7   | Errors in the callback put `error.message` in the 500 body.                                                                                                | Log the details and return a plain `Login failed` body.                                                                                                                                                                                                                                                                                                                                     |
| 8   | The `Secure` cookie rule depends on `NODE_ENV`, which is odd for a Rust binary.                                                                            | Keep reading `NODE_ENV` for compatibility with the deployed env. The image sets `NODE_ENV=production` the way the current Dockerfile does. Rename later if wanted.                                                                                                                                                                                                                          |
| 9   | No health endpoint.                                                                                                                                        | Add `GET /healthz`, which pings Mongo and returns 204, or 503 when Mongo is down. The binary gets a `healthcheck` subcommand that calls it, because distroless has no curl. The compose file uses that subcommand.                                                                                                                                                                          |
| 10  | `JWT_SECRET` is documented as base64 but used as raw UTF-8 bytes.                                                                                          | Decode it as standard base64 and use the bytes as the HS256 key. Startup fails if it's invalid or decodes to fewer than 32 bytes. Fix the wording in `.env.template`. At cutover, the old access tokens (at most 15 minutes left) stop working. The web client renews them silently. The iOS app signs the user out instead; see [iOS client](#ios-client). Refresh tokens aren't affected. |

## iOS client

The iOS/macOS app is
[`gulgle-project/gulgle-swift`](https://github.com/gulgle-project/gulgle-swift),
checked out at `~/workspace/gulgle-swift`. It calls
`/api/auth/github?platform=ios`, `GET /api/user/v1.0/current`, and `GET`/`PUT`
`/api/settings/v1.0`. The Rust server has to keep these working. What its code
shows (`AuthManager.swift`, `APIClient.swift`, `KeychainHelper.swift`):

- **No refresh at all.** The app only reads `token` from the callback
  fragment and ignores `refresh_token`. It never calls `/api/auth/refresh`.
  Locally it treats a token as expired 5 minutes before `exp`, and on a 401
  it signs the user out. So iOS sessions already end about 10 minutes after
  login.
  - For the rewrite, this means change 10 signs out any iOS user who logged
    in within the last 15 minutes. That's no worse than what happens to every
    iOS user today.
  - The callback fragment must still contain both `token` and
    `refresh_token`, so a future app version can use them.
- **Dates.** The app encodes and decodes `lastModified` with
  `JSONEncoder`/`JSONDecoder` set to `.iso8601`. It sends whole seconds
  (`2026-12-09T10:00:00Z`).
  - The server must accept RFC 3339 dates with and without fractional
    seconds. This needs a test.
  - The Node server sends `toISOString()` output, which always has
    milliseconds (`…00.000Z`). Foundation's `.iso8601` strategy doesn't accept
    fractional seconds on at least older OS versions, so **settings pull
    likely fails on iOS today.** Check this on a device. The Rust server keeps
    the millisecond format for the web client, so the fix belongs in the app.
- **JWT payload decoding.** `isTokenValid` decodes the payload with
  `Data(base64Encoded:)`. That's standard base64, not base64url, so a payload
  that contains `-` or `_` reads as invalid. The Rust server keeps the claim
  set to `{userId, iat, exp}`, which keeps the payload shape the same as
  today.

App fixes to make separately from this rewrite (issues in `gulgle-swift`):
store the refresh token and use it on 401, decode fractional-second dates,
and decode the JWT payload as base64url.

## Shared types

`packages/shared` keeps `SettingsDTO`, `Bang` and the other types for the web
app and the extension. For now the Rust structs mirror them by hand, and the
contract tests (phase 6) catch drift. If that becomes a burden, generate TS
from the Rust models with `ts-rs` later.

## Alternatives considered

**Laravel Rust** ([laravel.com/rust](https://laravel.com/rust)). The first
beta came out on 2026-12-01. It's built on axum and Tokio. It includes GitHub
social login, typed validation structs (which give 422s), compile-time-checked
models and migrations, and an isolated test harness. Not chosen for this
rewrite, for these reasons:

- It has no MongoDB support. Its databases are PostgreSQL, MySQL, MariaDB and
  SQLite. Adopting it means a data migration on top of the rewrite, so the
  cutover is no longer a simple image swap.
- It's a week old, and APIs and config can change before 1.0. It also needs
  Rust 1.99 or later.
- This server is eight JSON endpoints with a custom token scheme: rotating
  refresh families, a body-token path for iOS and exact cookie attributes.
  The framework's sessions, auth guards, queues, mail, Inertia and views would
  mostly go unused, and the custom auth would bypass its auth system anyway.

It's worth another look if gulgle later moves to Postgres or SQLite, or the
backend grows beyond settings sync. Because it's axum underneath, the handlers
and the refresh-token service from this plan should port without much change.

## Risks

- **Silent contract drift.** Cookie attributes, the redirect URL shapes or
  JSON field names could change without anyone noticing. The phase 6 contract
  suite, run against both servers, guards against this.
- **Date precision or format in `lastModified`.** The client compares
  timestamps, and a mismatch would cause false 409s. Test round-trips with
  millisecond values (web) and whole seconds (iOS).
- **Legacy data shapes in production.** Examples are numeric `externalId`s,
  settings missing `customBangs`, and bangs with extra fields. Before phase 8,
  dump a sample from the production DB (structure only, no personal data) and
  run it through the Rust deserializers.

## Open questions

1. Keep MongoDB? The plan assumes yes, so no data migration is needed.
   Postgres or SQLite would be a separate project after this one, and the
   point to look at Laravel Rust again.
2. Should the crate live in `apps/server-rs` until cutover (the proposal), or
   replace `apps/server` in place right away?
