-- Company-defined custom fields for bills, purchase orders, and vendors.
-- Custom fields never drive Payvy behaviour (matching, approval, workflows,
-- cards, limits, or payments); they are stored, shown, searched, filtered,
-- and exported only.

CREATE TABLE custom_field_defs (
    id         uuid PRIMARY KEY,
    org_id     uuid NOT NULL REFERENCES organizations(id),
    key        text NOT NULL CHECK (key ~ '^[a-z0-9_]{1,40}$'),
    label      text NOT NULL CHECK (length(trim(label)) BETWEEN 1 AND 120),
    applies_to text[] NOT NULL CHECK (
        cardinality(applies_to) >= 1
        AND applies_to <@ ARRAY['bill', 'purchase_order', 'vendor']::text[]
    ),
    kind       text NOT NULL CHECK (kind IN ('text', 'number', 'date', 'boolean', 'choice')),
    choices    jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(choices) = 'array'),
    required   jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(required) = 'object'),
    position   integer NOT NULL DEFAULT 0,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_by text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    retired_at timestamptz,
    retired_by text
);

CREATE UNIQUE INDEX custom_field_defs_live_key
    ON custom_field_defs (org_id, key)
    WHERE retired_at IS NULL;

CREATE INDEX custom_field_defs_org_pos
    ON custom_field_defs (org_id, position, key);

ALTER TABLE custom_field_defs ENABLE ROW LEVEL SECURITY;
ALTER TABLE custom_field_defs FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON custom_field_defs
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

ALTER TABLE bills
    ADD COLUMN custom jsonb NOT NULL DEFAULT '{}'::jsonb
    CHECK (jsonb_typeof(custom) = 'object');

ALTER TABLE vendors
    ADD COLUMN custom jsonb NOT NULL DEFAULT '{}'::jsonb
    CHECK (jsonb_typeof(custom) = 'object');
