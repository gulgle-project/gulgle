# Moving the sync server from MongoDB to PostgreSQL

Status: implemented in `apps/server-rs` (phases 1 to 3); production cutover
pending.

## Goal

Run the Rust sync server (`apps/server-rs`) on PostgreSQL instead of MongoDB,
with the same HTTP API, and move the production data over without logging web
users out.

Why:

- The pers VPS already runs PostgreSQL 18 for Ente and misc-service, with the
  same backup jobs. MongoDB is only there for gulgle, and its WiredTiger cache
  has to be capped to fit the VPS.
- misc-service is axum + sqlx on Postgres. gulgle can use the same stack,
  conventions and CI setup.
- Several things in the Mongo code exist only to work around missing
  features:
  - The update-then-insert-then-retry loop in the settings push.
  - The compare-and-set rotation of refresh token families, which avoids
    transactions.
  - The multi-collection user deletion.
  - The `$in [string, i64]` lookup for legacy numeric GitHub ids.

  Constraints, foreign keys and transactions replace all of these.

Non-goals: API changes, new features, client changes.

## Current data

Production: the `gulgle` database in `pers-gulgle`'s MongoDB, about 25 KB.

| Collection           | Content                                                                                                            | Notes                                                                       |
| -------------------- | ------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------- |
| `user`               | `_id` ObjectId, `provider`, `externalId`, `displayName?`, `email?`                                                 | `externalId` is a string, or a number for old users until they log in again |
| `settings`           | `userId` (ObjectId hex), `customBangs[]`, `defaultBang?`, `lastModified`                                           | Unique on `userId`                                                          |
| `auth`               | Pending OAuth logins: `auth_code`, `code_verifier`, `provider`, `platform`, `createdAt`                            | TTL 10 min                                                                  |
| `refreshTokenFamily` | One per login session: `familyId`, `userId`, `current {selector, tokenHash, createdAt}`, `expiresAt`, `revokedAt?` | TTL on `expiresAt`                                                          |
| `refreshToken`       | Every issued token: `selector`, `tokenHash`, `familyId`, `expiresAt`                                               | Used to detect replay; TTL on `expiresAt`                                   |

User ids reach clients in two places:

- The access JWT's `userId` claim, which lives 15 minutes.
- `refreshTokenFamily.userId`, server-side only.

## Target schema

One migration, `migrations/<version>_initial.sql`:

```sql
CREATE TABLE users (
    id                uuid PRIMARY KEY DEFAULT uuidv7(),
    provider          text NOT NULL,
    external_id       text NOT NULL,
    display_name      text,
    email             text,
    created_at        timestamptz NOT NULL DEFAULT now(),
    -- Only set for users imported from MongoDB, for support and debugging.
    legacy_object_id  text UNIQUE,
    UNIQUE (provider, external_id)
);

CREATE TABLE settings (
    user_id        uuid PRIMARY KEY REFERENCES users ON DELETE CASCADE,
    custom_bangs   jsonb NOT NULL DEFAULT '[]',
    default_bang   jsonb,
    last_modified  timestamptz NOT NULL
);

CREATE TABLE oauth_logins (
    auth_code      text PRIMARY KEY,
    provider       text NOT NULL,
    code_verifier  text NOT NULL,
    platform       text NOT NULL CHECK (platform IN ('web', 'ios')),
    created_at     timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE refresh_token_families (
    id                  uuid PRIMARY KEY,
    user_id             uuid NOT NULL REFERENCES users ON DELETE CASCADE,
    current_selector    text NOT NULL UNIQUE,
    current_token_hash  text NOT NULL,
    current_created_at  timestamptz NOT NULL,
    expires_at          timestamptz NOT NULL,
    created_at          timestamptz NOT NULL,
    revoked_at          timestamptz
);
CREATE INDEX ON refresh_token_families (user_id);

CREATE TABLE refresh_tokens (
    selector    text PRIMARY KEY,
    token_hash  text NOT NULL,
    family_id   uuid NOT NULL REFERENCES refresh_token_families ON DELETE CASCADE,
    expires_at  timestamptz NOT NULL,
    created_at  timestamptz NOT NULL
);
CREATE INDEX ON refresh_tokens (family_id);
CREATE INDEX ON refresh_tokens (expires_at);
```

Decisions:

- **UUIDv7 user ids** (PostgreSQL 18's built-in `uuidv7()`), with the old
  ObjectId kept in `legacy_object_id`.
  - Changing the id invalidates access JWTs issued before the cutover. That
    costs at most 15 minutes of tokens, and it's invisible on the web: the
    client refreshes once on a 401 (`apps/web/src/lib/api-client.ts`), and
    refresh tokens are migrated.
  - The iOS app logs out on a 401. Its sessions already end after about
    10 minutes because it never refreshes, so the cutover costs iOS users at
    most one extra login.
  - Refresh tokens issued before the cutover must keep working. This is a
    hard requirement: the importer maps their families to the new user ids,
    and a test refreshes with an imported token.
  - Rejected: keep `id text` holding the ObjectId hex and generate new
    ObjectIds in Rust. Nobody is logged out, but the schema keeps a
    MongoDB-shaped key forever.
- **Bangs stay JSON** (`jsonb`). Settings are always read and written whole,
  and serde already validates them. A `custom_bangs` table would add joins and
  ordering columns for no query that needs them.
- **`external_id` is always text.** The import converts legacy numbers, so the
  login lookup becomes a plain `WHERE provider = $1 AND external_id = $2`.
- **Foreign keys with `ON DELETE CASCADE`.** Account deletion becomes
  `DELETE FROM users WHERE id = $1`.
- **No TTL indexes in Postgres.**
  - The callback already rejects logins older than 10 minutes, and rotation
    already checks `expires_at`, so expired rows are never used.
  - A background task deletes expired `oauth_logins`, `refresh_tokens` and
    `refresh_token_families` every hour; the tables stay tiny.
- **Timestamps:** `timestamptz` stores microseconds; clients send
  milliseconds. The settings conflict check compares exact values, as today.

## Queries that change shape

**Settings push**, one statement instead of update, insert and retry:

```sql
INSERT INTO settings (user_id, custom_bangs, default_bang, last_modified)
VALUES ($1, $2, $3, $4)
ON CONFLICT (user_id) DO UPDATE
    SET custom_bangs = excluded.custom_bangs,
        default_bang = excluded.default_bang,
        last_modified = excluded.last_modified
    WHERE settings.last_modified <= excluded.last_modified
RETURNING user_id
```

No row returned means the stored version is newer, so the server answers 409.
A foreign key violation means the user was deleted, so it answers 401; this
replaces `require_existing_user` on the write path.

**Settings pull:** `INSERT ... ON CONFLICT DO NOTHING`, then `SELECT`, which
removes the duplicate-key race handling.

**Refresh rotation**, in one transaction:

```sql
UPDATE refresh_token_families
SET current_selector = $3, current_token_hash = $4, current_created_at = $5
WHERE current_selector = $1 AND current_token_hash = $2
  AND revoked_at IS NULL AND expires_at > $5
RETURNING id, user_id, expires_at
```

Then insert the new `refresh_tokens` row.

- Zero rows for a known token means replay: set `revoked_at` on its family.
- The `RefreshSessionStore` trait stays as it is, and only the implementation
  changes, so the six existing unit tests keep testing the token logic.
- `create` (family plus first token) becomes atomic, which it isn't today.

**Login:** `INSERT INTO users ... ON CONFLICT (provider, external_id) DO UPDATE
SET display_name = ..., email = ... RETURNING id`. This replaces find, then
insert or update.

**`/healthz`:** `SELECT 1`.

## Stack changes

- Add `sqlx` 0.9 with `runtime-tokio`, `postgres`, `migrate`, `macros`,
  `chrono`, `uuid` and `json`, matching misc-service. No TLS: the database is
  on the stack's internal network.
- Use compile-time checked `query!`/`query_as!` macros, with the `.sqlx/`
  offline cache committed. CI and the Docker build compile with
  `SQLX_OFFLINE=true`, so a query missing from the cache fails the build, and
  the tests run every query against a real database.
- Embed migrations with `sqlx::migrate!()` and run them at startup, before
  listening. This replaces `prepare_database`.
- Replace `bson::DateTime` with `chrono::DateTime<Utc>` in models and DTOs. The
  JS date (de)serializers stay.
- Config: `DATABASE_URL` replaces `MONGO_URL`. Pool size 5.
- Remove the `mongodb` and `bson` crates in the cleanup release (phase 5);
  the importer needs them until then.

## Moving the data

The importer is a module in the server, used for one release:

- If `MONGO_IMPORT_URL` is set, the server imports at startup, after the
  migrations and before it listens.
- It runs in one Postgres transaction and records completion in an
  `mongo_import` table. If that row exists, it does nothing, so restarts and
  forgotten env vars are harmless. If `users` already has rows, it refuses
  to run.
- What it copies:

  | MongoDB              | PostgreSQL               | Notes                                                                                                             |
  | -------------------- | ------------------------ | ----------------------------------------------------------------------------------------------------------------- |
  | `user`               | `users`                  | Numeric `externalId` becomes text. Missing `displayName`/`email` stay NULL. `legacy_object_id` holds the ObjectId |
  | `settings`           | `settings`               | `userId` mapped through `legacy_object_id`. Settings without a matching user are skipped and logged               |
  | `refreshTokenFamily` | `refresh_token_families` | Only families not revoked and not expired, user mapped. `familyId` must parse as a UUID (it's a v4 UUID today)    |
  | `refreshToken`       | `refresh_tokens`         | Only tokens of imported families                                                                                  |

  `auth` isn't copied, so logins in flight during the cutover have to be
  started again.

- Any row it can't decode or insert fails the whole import, naming the
  document. So does an imported session without a record of its current
  token. It logs the number of rows imported per table.
- Reusing the Rust models means decoding already handles every legacy shape
  the server reads today.

Why at startup, and not as a separate job:

- The cutover becomes one infrastructure change.
- Compose stops the old container before it starts the new one, so nothing
  can write to MongoDB after the import has read it.
- With 25 KB of data, the import adds well under a second to startup.

## Production cutover

All changes go to the `pers-gulgle` stack in the infrastructure repo.

1. **Add PostgreSQL** next to MongoDB, copying misc-service's service:
   `postgres:18`, data in `/var/lib/doco-cd/gulgle/postgres`, and
   `GULGLE_DB_PASSWORD` (hex) in `secrets/gulgle.enc.env`. The app keeps using
   MongoDB. Deploy it and check that it's healthy.
2. **Switch the app**, in one PR:
   - Use the new image tag.
   - Set `DATABASE_URL=postgres://gulgle:...@postgres:5432/gulgle`.
   - Set `MONGO_IMPORT_URL` to the old `MONGO_URL`.
   - Add a dependency on `postgres` being healthy, keeping the one on `mongo`.

   Doco-CD redeploys, the server imports and starts. Downtime is one container
   restart.

3. **Verify:**
   - The import log line.
   - `/healthz`.
   - Web login, settings pull and push.
   - That a web session from before the cutover still refreshes.
   - Row counts in Postgres against the counts in MongoDB.
4. **Backups:** replace the `mongodump` `backup-dump` job with misc-service's
   `pg_dump --format=custom` job, and update the restore steps in the stack
   README. Run the job once by hand and restore it into a scratch container.

**Rollback**, for as long as MongoDB stays: revert the step 2 PR. The old
image starts on the untouched MongoDB data. Anything written after the cutover
is lost: new users, settings pushes, rotated refresh tokens. Users whose
refresh token rotated after the cutover have to log in again.

## Phases

1. **Postgres store.**
   - Migration, sqlx, the new queries.
   - `PgRefreshSessionStore`.
   - Handlers run their queries directly, as they did with MongoDB.
   - The background expiry task.
   - Every existing integration test passes against Postgres; `#[sqlx::test]`
     gives each test a fresh migrated database, which replaces the
     `test_<uuid>` Mongo databases.
2. **Importer.**
   - `MONGO_IMPORT_URL`, `mongo_import`, the mapping above.
   - Tests that seed MongoDB with every legacy shape (numeric `externalId`, no
     `displayName`, orphaned settings, revoked and expired families) and check
     the result, including refreshing with an imported refresh token.
3. **Dev, CI and image.**
   - `docker-compose.yaml` gets `postgres:18` and keeps `mongo` for the
     importer tests until phase 5.
   - CI: `SQLX_OFFLINE=true`, and `DATABASE_URL` for the tests.
   - Dockerfile: copy `.sqlx`, set `SQLX_OFFLINE=true`.
4. **Production cutover**, as above, in the infrastructure repo.
5. **Cleanup**, after about two weeks without a rollback:
   - Remove the importer, `mongodb`, `bson`, `MONGO_IMPORT_URL` and the
     `mongo` compose service.
   - In the infrastructure repo: remove the `mongo` service, the Mongo
     passwords from `gulgle.enc.env`, `init/create-user.js` and
     `/var/lib/doco-cd/gulgle/mongo`.
   - Keep the last `mongodump` in Restic until retention removes it.

Phases 1 to 3 are one PR in this repo. Phase 4 is two PRs in the
infrastructure repo. Phase 5 is one PR in each.

## Risks

- **A wrong id mapping silently detaches settings from users.** Mitigations:
  - The importer stops on any row it can't import. It only skips settings and
    sessions of users that don't exist, and logs each one.
  - The step 3 checks.
  - Rollback stays available while MongoDB is kept.
- **The VPS has little memory.** Postgres 18 with default settings uses about
  30-50 MB idle, less than the capped MongoDB.
- **sqlx offline cache drift.** CI compiles offline, so a query missing from
  the cache fails it.
- **The import runs on every startup until phase 5.** It's a no-op after the
  first success because of `mongo_import`, but the env var should still go
  away in phase 5.

## Decisions

Approved on 2026-12-11:

1. UUIDv7 user ids, as long as refresh tokens from before the cutover keep
   working.
2. Automatic import at startup.
3. Removing the Node server (`apps/server`) is a separate PR, independent of
   this one. This work stays in `apps/server-rs`.
