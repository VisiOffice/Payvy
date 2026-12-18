-- Shared OIDC sign-in and organisation directory linking (docs/shared-sign-in.md).
--
-- Tenant tables (`suite_links`, `suite_subjects`, `directory_webhook_events`,
-- `directory_suspensions`, `directory_notices`) carry `org_id`, `ENABLE` +
-- `FORCE ROW LEVEL SECURITY`, and the strict `org_isolation` policy.
--
-- Pre-authentication routing and protocol tables (`suite_org_routes`,
-- `suite_attempts`, `suite_choice_tickets`, `suite_session_routes`,
-- `suite_logout_jtis`) hold only opaque lookup keys, hashes, or sealed values,
-- following the same pattern as `sso_*_routes`, `email_proofs`, and `sessions`.

CREATE TABLE suite_links (
    org_id uuid PRIMARY KEY REFERENCES organizations(id) ON DELETE CASCADE,
    directory_organisation_id uuid NOT NULL UNIQUE,
    issuer text NOT NULL,
    disabled_at timestamptz,
    disabled_reason text,
    disabled_by text,
    linked_by text NOT NULL,
    linked_at timestamptz NOT NULL,
    updated_by text NOT NULL,
    updated_at timestamptz NOT NULL
);

CREATE TABLE suite_subjects (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    issuer text NOT NULL,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    sub text NOT NULL CHECK (length(sub) BETWEEN 1 AND 255),
    bound_at timestamptz NOT NULL,
    UNIQUE (org_id, issuer, person_id),
    UNIQUE (org_id, issuer, sub)
);

CREATE INDEX suite_subjects_org_issuer ON suite_subjects (org_id, issuer);

CREATE TABLE directory_webhook_events (
    org_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    event_id text NOT NULL CHECK (length(event_id) BETWEEN 1 AND 255),
    event_type text NOT NULL,
    received_at timestamptz NOT NULL,
    PRIMARY KEY (org_id, event_id)
);

CREATE INDEX directory_webhook_events_received ON directory_webhook_events (org_id, received_at);

-- Unbound active people in a linked company who do not match any directory
-- member: their credentials and agent connections are revoked while their
-- Payvy roles stay intact until an Admin removes them or they bind.
CREATE TABLE directory_suspensions (
    org_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    suspended_at timestamptz NOT NULL,
    reason text NOT NULL,
    PRIMARY KEY (org_id, person_id)
);

-- Active directory alerts surfaced to Admins in Waiting on you (`inbox.get`)
-- and used to record guard / last-admin skip events once per state change.
CREATE TABLE directory_notices (
    org_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('last_admin_removal_blocked', 'reconcile_guard_triggered')),
    subject_key text NOT NULL CHECK (length(subject_key) BETWEEN 1 AND 255),
    person_id uuid REFERENCES people(id) ON DELETE CASCADE,
    details jsonb NOT NULL DEFAULT '{}'::jsonb,
    first_seen_at timestamptz NOT NULL,
    last_seen_at timestamptz NOT NULL,
    PRIMARY KEY (org_id, kind, subject_key)
);

DO $$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY[
        'suite_links',
        'suite_subjects',
        'directory_webhook_events',
        'directory_suspensions',
        'directory_notices'
    ] LOOP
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

-- Narrow non-RLS routing table mapping directory organisations <-> Payvy orgs
-- and recording whether emailed sign-in links are blocked (`enforced`).
CREATE TABLE suite_org_routes (
    org_id uuid PRIMARY KEY REFERENCES organizations(id) ON DELETE CASCADE,
    directory_organisation_id uuid NOT NULL UNIQUE,
    issuer text NOT NULL,
    enforced boolean NOT NULL DEFAULT true
);

CREATE INDEX suite_org_routes_issuer ON suite_org_routes (issuer);

-- Server-wide OIDC authorization state for shared sign-in (single-use).
CREATE TABLE suite_attempts (
    state_hash text PRIMARY KEY,
    nonce text NOT NULL,
    pkce_verifier_sealed bytea NOT NULL,
    browser_hash text NOT NULL,
    return_to text NOT NULL,
    target_org_id uuid REFERENCES organizations(id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    used_at timestamptz
);

CREATE INDEX suite_attempts_expires ON suite_attempts (expires_at);

-- Short-lived single-use ticket when shared sign-in offers multiple companies
-- or lets an organisation owner create a new linked company.
CREATE TABLE suite_choice_tickets (
    token_hash text PRIMARY KEY,
    issuer text NOT NULL,
    sub text NOT NULL,
    email text NOT NULL,
    name text,
    sid text,
    return_to text NOT NULL,
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    used_at timestamptz
);

CREATE INDEX suite_choice_tickets_expires ON suite_choice_tickets (expires_at);

-- Narrow pre-auth routing table for OIDC Back-Channel Logout: stores only
-- opaque SHA-256 hashes of (issuer, sub) and (issuer, sid) -> session token hash.
CREATE TABLE suite_session_routes (
    session_token_hash text PRIMARY KEY REFERENCES sessions(token_hash) ON DELETE CASCADE,
    issuer_sub_hash text NOT NULL,
    issuer_sid_hash text,
    expires_at timestamptz NOT NULL
);

CREATE INDEX suite_session_routes_sub ON suite_session_routes (issuer_sub_hash);
CREATE INDEX suite_session_routes_sid ON suite_session_routes (issuer_sid_hash)
    WHERE issuer_sid_hash IS NOT NULL;

-- Replay cache for OIDC Back-Channel Logout `jti` values (hashed).
CREATE TABLE suite_logout_jtis (
    jti_hash text PRIMARY KEY,
    expires_at timestamptz NOT NULL
);

CREATE INDEX suite_logout_jtis_expires ON suite_logout_jtis (expires_at);

-- Allow browser sessions authenticated via shared sign-in (`auth_method = 'suite'`)
-- and carry the verified OIDC subject and optional session id on the session row.
ALTER TABLE sessions DROP CONSTRAINT IF EXISTS sessions_auth_method_check;
ALTER TABLE sessions ADD CONSTRAINT sessions_auth_method_check
    CHECK (auth_method IN ('link', 'sso', 'suite'));

ALTER TABLE sessions DROP CONSTRAINT IF EXISTS sessions_auth_method_conn_check;
ALTER TABLE sessions ADD CONSTRAINT sessions_auth_method_conn_check
    CHECK ((auth_method IN ('link', 'suite') AND sso_connection_id IS NULL)
        OR (auth_method = 'sso' AND sso_connection_id IS NOT NULL));

ALTER TABLE sessions ADD COLUMN suite_sub text;
ALTER TABLE sessions ADD COLUMN suite_sid text;
