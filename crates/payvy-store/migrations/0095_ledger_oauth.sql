-- Shared OAuth 2.0 staged authorization and token health for accounting
-- ledgers (#275: QuickBooks Online, Xero, future OAuth ledgers).
-- Credentials and PKCE verifiers are sealed with PAYVY_SECRETS_KEY; no raw
-- tokens or upstream error bodies are stored here.
--
-- Mutable OAuth runtime tokens and health live on their own 1:1 table
-- (`ledger_oauth_tokens`) so standalone atomic token refreshes never contend
-- with (or self-deadlock on) row locks held on `ledger_connections`.

CREATE TABLE ledger_authorizations (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    actor text NOT NULL,
    provider text NOT NULL CHECK (provider IN ('qbo', 'xero', 'netsuite')),
    environment text NOT NULL CHECK (environment IN ('production', 'sandbox')),
    client_id text NOT NULL,
    redirect_uri text NOT NULL,
    state_hash text NOT NULL UNIQUE,
    pkce_verifier_sealed bytea,
    status text NOT NULL CHECK (status IN ('pending', 'exchanging', 'ready', 'failed', 'used')),
    credentials_sealed bytea,
    discovered_entities jsonb NOT NULL DEFAULT '[]',
    expires_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL
);

ALTER TABLE ledger_authorizations ENABLE ROW LEVEL SECURITY;
ALTER TABLE ledger_authorizations FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON ledger_authorizations
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);

ALTER TABLE ledger_connections
    ADD COLUMN oauth_client_id text;

CREATE TABLE ledger_oauth_tokens (
    connection_id uuid PRIMARY KEY REFERENCES ledger_connections(id),
    org_id uuid NOT NULL REFERENCES organizations(id),
    credentials_sealed bytea NOT NULL,
    token_expires_at timestamptz NOT NULL,
    refresh_expires_at timestamptz,
    last_health_check_at timestamptz,
    next_health_check_at timestamptz,
    last_health_error text,
    health_failures integer NOT NULL DEFAULT 0 CHECK (health_failures BETWEEN 0 AND 5),
    needs_reauth boolean NOT NULL DEFAULT false
);

ALTER TABLE ledger_oauth_tokens ENABLE ROW LEVEL SECURITY;
ALTER TABLE ledger_oauth_tokens FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON ledger_oauth_tokens
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);

CREATE INDEX ledger_oauth_tokens_due
    ON ledger_oauth_tokens (org_id, next_health_check_at)
    WHERE NOT needs_reauth AND next_health_check_at IS NOT NULL;
