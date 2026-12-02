-- OAuth 2.1 + PKCE agent connections for remote MCP clients.
--
-- `oauth_clients` is global (dynamic client registration happens before any
-- person or company signs in, like `email_proofs`).
--
-- `agent_connections`, `oauth_codes`, and `oauth_tokens` are organization-
-- scoped with row-level security (ENABLE + FORCE). Because authorization codes
-- and bearer/refresh tokens are presented by hash before the organization is
-- known (the same pre-org lookup pattern as `actor_for_key_hash` on api_keys),
-- `oauth_codes` and `oauth_tokens` carry a narrow SELECT-only policy that
-- reveals only the single row whose SHA-256 hash matches `payvy.oauth_hash`.
-- Every subsequent read and write in the transaction sets `payvy.org_id` and
-- runs under `org_isolation`.

CREATE TABLE oauth_clients (
    id uuid PRIMARY KEY,
    client_name text NOT NULL CHECK (length(btrim(client_name)) BETWEEN 1 AND 200),
    redirect_uris text[] NOT NULL CHECK (cardinality(redirect_uris) >= 1),
    created_at timestamptz NOT NULL
);

CREATE TABLE agent_connections (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    client_id uuid NOT NULL REFERENCES oauth_clients(id),
    client_name text NOT NULL,
    redirect_host text NOT NULL,
    actor text NOT NULL CHECK (actor ~ '^[a-z0-9][a-z0-9._-]{0,63}$'),
    scopes text[] NOT NULL CHECK (cardinality(scopes) >= 1),
    approved_by text NOT NULL,
    approved_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    last_used_at timestamptz,
    revoked_at timestamptz,
    revoked_by text
);

CREATE INDEX agent_connections_org
    ON agent_connections (org_id, approved_at DESC);
CREATE UNIQUE INDEX agent_connections_active_actor
    ON agent_connections (org_id, actor) WHERE revoked_at IS NULL;

ALTER TABLE agent_connections ENABLE ROW LEVEL SECURITY;
ALTER TABLE agent_connections FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON agent_connections
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

CREATE TABLE oauth_codes (
    code_hash text PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    connection_id uuid NOT NULL REFERENCES agent_connections(id) ON DELETE CASCADE,
    client_id uuid NOT NULL REFERENCES oauth_clients(id),
    redirect_uri text NOT NULL,
    code_challenge text NOT NULL,
    resource text NOT NULL,
    scopes text[] NOT NULL,
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    consumed_at timestamptz
);

CREATE INDEX oauth_codes_connection
    ON oauth_codes (connection_id);

ALTER TABLE oauth_codes ENABLE ROW LEVEL SECURITY;
ALTER TABLE oauth_codes FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON oauth_codes
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
CREATE POLICY oauth_hash_lookup ON oauth_codes
    FOR SELECT
    USING (code_hash = NULLIF(current_setting('payvy.oauth_hash', true), ''));

CREATE TABLE oauth_tokens (
    token_hash text PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    connection_id uuid NOT NULL REFERENCES agent_connections(id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('access', 'refresh')),
    scopes text[] NOT NULL,
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    rotated_at timestamptz,
    revoked_at timestamptz
);

CREATE INDEX oauth_tokens_connection
    ON oauth_tokens (connection_id);

ALTER TABLE oauth_tokens ENABLE ROW LEVEL SECURITY;
ALTER TABLE oauth_tokens FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON oauth_tokens
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
CREATE POLICY oauth_hash_lookup ON oauth_tokens
    FOR SELECT
    USING (token_hash = NULLIF(current_setting('payvy.oauth_hash', true), ''));
