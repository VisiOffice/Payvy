-- Vendor groups (person-only) and company-wide versioned workflow rules (CEL).
-- Rules only add requirements; bills pin their rule set version at creation so
-- a later rule change never rewrites a bill already in flight.

CREATE TABLE vendor_groups (
    id          uuid PRIMARY KEY,
    org_id      uuid NOT NULL REFERENCES organizations(id),
    name        text NOT NULL CHECK (name ~ '^[a-z0-9][a-z0-9_-]{0,59}$'),
    description text,
    created_by  text NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    retired_at  timestamptz,
    retired_by  text,
    CHECK ((retired_at IS NULL) = (retired_by IS NULL))
);

CREATE UNIQUE INDEX vendor_groups_live_name
    ON vendor_groups (org_id, name)
    WHERE retired_at IS NULL;

CREATE INDEX vendor_groups_org_name
    ON vendor_groups (org_id, name, created_at);

CREATE TABLE vendor_group_memberships (
    org_id    uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL REFERENCES vendors(id),
    group_id  uuid NOT NULL REFERENCES vendor_groups(id),
    added_by  text NOT NULL,
    added_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (vendor_id, group_id)
);

CREATE INDEX vendor_group_memberships_org_group
    ON vendor_group_memberships (org_id, group_id);

CREATE INDEX vendor_group_memberships_org_vendor
    ON vendor_group_memberships (org_id, vendor_id);

-- Company-wide immutable workflow rule set versions:
-- proposed -> active -> superseded, or proposed -> declined.
-- At most one active version per company; version numbers are assigned only
-- upon acceptance so declined proposals never burn a version number.
CREATE TABLE rule_set_versions (
    id          uuid PRIMARY KEY,
    org_id      uuid NOT NULL REFERENCES organizations(id),
    version     integer CHECK (version IS NULL OR version > 0),
    definition  jsonb NOT NULL CHECK (jsonb_typeof(definition) = 'object'),
    status      text NOT NULL CHECK (status IN ('proposed', 'active', 'superseded', 'declined')),
    reason      text,
    proposed_by text NOT NULL,
    decided_by  text,
    decided_at  timestamptz,
    created_at  timestamptz NOT NULL DEFAULT now(),
    CHECK ((status IN ('active', 'superseded')) = (version IS NOT NULL))
);

CREATE UNIQUE INDEX rule_set_versions_one_active
    ON rule_set_versions (org_id)
    WHERE status = 'active';

CREATE UNIQUE INDEX rule_set_versions_org_version
    ON rule_set_versions (org_id, version)
    WHERE version IS NOT NULL;

CREATE INDEX rule_set_versions_org_created
    ON rule_set_versions (org_id, created_at DESC);

ALTER TABLE bills
    ADD COLUMN rule_set_version_id uuid REFERENCES rule_set_versions(id);

DO $$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['vendor_groups', 'vendor_group_memberships', 'rule_set_versions'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY org_isolation ON %I USING (org_id = NULLIF(current_setting(''payvy.org_id'', true), '''')::uuid) WITH CHECK (org_id = NULLIF(current_setting(''payvy.org_id'', true), '''')::uuid)',
            t
        );
    END LOOP;
END $$;
