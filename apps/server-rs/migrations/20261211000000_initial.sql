CREATE TABLE users (
    id               uuid PRIMARY KEY DEFAULT uuidv7(),
    provider         text NOT NULL,
    external_id      text NOT NULL,
    display_name     text,
    email            text,
    created_at       timestamptz NOT NULL DEFAULT now(),
    -- The MongoDB ObjectId (hex) of users imported from there.
    legacy_object_id text UNIQUE,
    UNIQUE (provider, external_id)
);

-- Bangs are always read and written whole, and validated by the server.
CREATE TABLE settings (
    user_id       uuid PRIMARY KEY REFERENCES users ON DELETE CASCADE,
    custom_bangs  jsonb NOT NULL DEFAULT '[]',
    default_bang  jsonb,
    last_modified timestamptz NOT NULL
);

-- Pending OAuth logins, keyed by the `sso-auth-code` cookie.
CREATE TABLE oauth_logins (
    auth_code     text PRIMARY KEY,
    provider      text NOT NULL,
    code_verifier text NOT NULL,
    platform      text NOT NULL CHECK (platform IN ('web', 'ios')),
    created_at    timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ON oauth_logins (created_at);

-- One login session; only its current refresh token is valid.
CREATE TABLE refresh_token_families (
    id                 uuid PRIMARY KEY,
    user_id            uuid NOT NULL REFERENCES users ON DELETE CASCADE,
    current_selector   text NOT NULL UNIQUE,
    current_token_hash text NOT NULL,
    current_created_at timestamptz NOT NULL,
    expires_at         timestamptz NOT NULL,
    created_at         timestamptz NOT NULL,
    revoked_at         timestamptz
);
CREATE INDEX ON refresh_token_families (user_id);
CREATE INDEX ON refresh_token_families (expires_at);

-- Every token a family has issued, to recognise replayed old ones.
CREATE TABLE refresh_tokens (
    selector   text PRIMARY KEY,
    token_hash text NOT NULL,
    family_id  uuid NOT NULL REFERENCES refresh_token_families ON DELETE CASCADE,
    expires_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL
);
CREATE INDEX ON refresh_tokens (family_id);
