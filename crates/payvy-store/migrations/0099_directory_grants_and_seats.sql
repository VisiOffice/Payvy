-- Pending directory role grants and seat-refused Waiting-on-you notices (#289, PR 2).
--
-- Grant state (`pending`, `expired`, `cancelled`, `applied`) is derived from
-- `granted_at`, `cancelled_at`, `applied_at`, and `Cx::now` — never stored.
-- Tenant table carries `org_id`, `ENABLE` + `FORCE ROW LEVEL SECURITY`, and
-- the strict `org_isolation` policy.

CREATE TABLE directory_role_grants (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    directory_organisation_id uuid NOT NULL,
    issuer text NOT NULL,
    email text NOT NULL CHECK (email = lower(email) AND length(email) BETWEEN 3 AND 320),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    actor text NOT NULL CHECK (length(actor) BETWEEN 1 AND 64),
    roles text[] NOT NULL CHECK (cardinality(roles) BETWEEN 1 AND 5),
    granted_by text NOT NULL,
    granted_at timestamptz NOT NULL,
    invitation_id uuid NOT NULL,
    invitation_expires_at timestamptz NOT NULL,
    last_invited_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    updated_by text NOT NULL,
    cancelled_at timestamptz,
    cancelled_by text,
    applied_at timestamptz,
    applied_person_id uuid REFERENCES people(id) ON DELETE SET NULL,
    CHECK (NOT (cancelled_at IS NOT NULL AND applied_at IS NOT NULL))
);

-- Non-unique because expired grants stay uncancelled/unapplied for derived
-- state and 7-day visibility; `store::lock_roles` serializes grant writes
-- per company so at most one live (unexpired) grant exists per (org_id, email).
CREATE INDEX directory_role_grants_org_email
    ON directory_role_grants (org_id, email)
    WHERE cancelled_at IS NULL AND applied_at IS NULL;

CREATE INDEX directory_role_grants_org_granted
    ON directory_role_grants (org_id, granted_at DESC);

ALTER TABLE directory_role_grants ENABLE ROW LEVEL SECURITY;
ALTER TABLE directory_role_grants FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON directory_role_grants
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

-- Reuse `directory_notices` for Waiting-on-you seat-refusal alerts, durable
-- `seat_pending` markers, and retry state.
ALTER TABLE directory_notices DROP CONSTRAINT IF EXISTS directory_notices_kind_check;
ALTER TABLE directory_notices ADD CONSTRAINT directory_notices_kind_check
    CHECK (kind IN ('last_admin_removal_blocked', 'reconcile_guard_triggered', 'seat_refused', 'seat_pending'));
