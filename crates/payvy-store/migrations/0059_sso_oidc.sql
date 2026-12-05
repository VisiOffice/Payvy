-- OpenID Connect single sign-on (docs/sso.md).
--
-- All tenant tables (`sso_connections`, `sso_domains`, `sso_subjects`,
-- `sso_attempts`) carry `org_id`, `ENABLE` + `FORCE ROW LEVEL SECURITY`, and
-- the strict `org_isolation` policy.
--
-- Pre-authentication cross-company lookups (domain discovery, start-by-connection,
-- callback state routing, and SSO-required checks during email-link auth) go
-- through three narrow, non-RLS routing tables (`sso_org_routes`,
-- `sso_domain_routes`, `sso_attempt_routes`) holding only opaque lookup keys
-- and `org_id` — zero secrets, zero tokens, zero emails, zero subjects — exact
-- same pattern as `email_proofs` and `sessions`.

CREATE TABLE sso_connections (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL UNIQUE REFERENCES organizations(id),
    issuer text NOT NULL,
    client_id text NOT NULL,
    -- Sealed with PAYVY_SECRETS_KEY (`secrets.rs`, purpose `sso:{id}`).
    client_secret_sealed bytea NOT NULL,
    status text NOT NULL CHECK (status IN ('draft', 'active', 'disabled')),
    required boolean NOT NULL DEFAULT false,
    session_hours integer NOT NULL DEFAULT 12 CHECK (session_hours BETWEEN 1 AND 24),
    last_test_actor text,
    last_test_at timestamptz,
    last_success_at timestamptz,
    last_failure_at timestamptz,
    last_failure_reason text,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    updated_by text NOT NULL,
    updated_at timestamptz NOT NULL,
    CHECK (NOT required OR status = 'active'),
    UNIQUE (org_id, id)
);

CREATE TABLE sso_domains (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    connection_id uuid NOT NULL,
    domain text NOT NULL CHECK (domain = lower(domain) AND length(domain) BETWEEN 3 AND 253),
    verify_token text NOT NULL,
    verified_at timestamptz,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    FOREIGN KEY (org_id, connection_id) REFERENCES sso_connections (org_id, id) ON DELETE CASCADE,
    UNIQUE (connection_id, domain)
);

-- A verified domain belongs to at most one connection across all companies.
CREATE UNIQUE INDEX sso_domains_verified_unique
    ON sso_domains (domain)
    WHERE verified_at IS NOT NULL;

CREATE TABLE sso_subjects (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    connection_id uuid NOT NULL,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    sub text NOT NULL CHECK (length(sub) BETWEEN 1 AND 255),
    bound_at timestamptz NOT NULL,
    FOREIGN KEY (org_id, connection_id) REFERENCES sso_connections (org_id, id) ON DELETE CASCADE,
    UNIQUE (connection_id, person_id),
    UNIQUE (connection_id, sub)
);

CREATE TABLE sso_attempts (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    connection_id uuid NOT NULL,
    state_hash text NOT NULL UNIQUE,
    nonce text NOT NULL,
    pkce_verifier_sealed bytea NOT NULL,
    browser_hash text NOT NULL,
    return_to text NOT NULL,
    is_test boolean NOT NULL DEFAULT false,
    test_actor text,
    email text,
    outcome text CHECK (outcome IS NULL OR outcome IN (
        'ok', 'not_a_person', 'subject_changed', 'token_invalid', 'provider_error', 'expired'
    )),
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    used_at timestamptz,
    FOREIGN KEY (org_id, connection_id) REFERENCES sso_connections (org_id, id) ON DELETE CASCADE
);

CREATE INDEX sso_attempts_history
    ON sso_attempts (org_id, created_at DESC);

DO $$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['sso_connections', 'sso_domains', 'sso_subjects', 'sso_attempts'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY org_isolation ON %I
             USING (org_id = NULLIF(current_setting(''payvy.org_id'', true), '''')::uuid)
             WITH CHECK (org_id = NULLIF(current_setting(''payvy.org_id'', true), '''')::uuid)',
            t
        );
    END LOOP;
END $$;

-- Narrow non-RLS pre-authentication routing tables (no secrets, no PII).
CREATE TABLE sso_org_routes (
    org_id uuid PRIMARY KEY REFERENCES organizations(id) ON DELETE CASCADE,
    connection_id uuid NOT NULL UNIQUE,
    status text NOT NULL CHECK (status IN ('draft', 'active', 'disabled')),
    required boolean NOT NULL DEFAULT false,
    session_hours integer NOT NULL DEFAULT 12 CHECK (session_hours BETWEEN 1 AND 24)
);

CREATE TABLE sso_domain_routes (
    domain text PRIMARY KEY CHECK (domain = lower(domain)),
    org_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    connection_id uuid NOT NULL
);

CREATE INDEX sso_domain_routes_org ON sso_domain_routes (org_id);

CREATE TABLE sso_attempt_routes (
    state_hash text PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    expires_at timestamptz NOT NULL
);

CREATE INDEX sso_attempt_routes_expires ON sso_attempt_routes (expires_at);

-- Track how each browser session was created so SSO sessions cannot switch
-- companies, expire within `session_hours`, and satisfy `sso.require`.
ALTER TABLE sessions ADD COLUMN auth_method text NOT NULL DEFAULT 'link'
    CHECK (auth_method IN ('link', 'sso'));
ALTER TABLE sessions ADD COLUMN sso_connection_id uuid;
ALTER TABLE sessions ADD CONSTRAINT sessions_auth_method_conn_check
    CHECK ((auth_method = 'link' AND sso_connection_id IS NULL)
        OR (auth_method = 'sso' AND sso_connection_id IS NOT NULL));

-- Hosted entitlement for SSO (`sso.configure` and `sso.activate`).
ALTER TABLE org_entitlements ADD COLUMN sso boolean NOT NULL DEFAULT false;
