-- Shared OAuth 2.0 staged authorization and token health for accounting
-- ledgers (#275: QuickBooks Online, Xero, future OAuth ledgers).
-- Credentials and PKCE verifiers are sealed with PAYVY_SECRETS_KEY; no raw
-- tokens or upstream error bodies are stored here.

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
    status text NOT NULL CHECK (status IN ('pending', 'ready', 'failed', 'used')),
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
    ADD COLUMN oauth_client_id text,
    ADD COLUMN token_expires_at timestamptz,
    ADD COLUMN refresh_expires_at timestamptz,
    ADD COLUMN last_health_check_at timestamptz,
    ADD COLUMN next_health_check_at timestamptz,
    ADD COLUMN last_health_error text,
    ADD COLUMN health_failures integer NOT NULL DEFAULT 0 CHECK (health_failures BETWEEN 0 AND 5);

CREATE INDEX ledger_connections_oauth_due
    ON ledger_connections (org_id, next_health_check_at)
    WHERE status = 'active' AND auth_kind = 'authorization_code' AND next_health_check_at IS NOT NULL;
