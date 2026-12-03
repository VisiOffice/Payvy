-- Vendor page rules (docs/document-pages.md): per-vendor rules set by a
-- person to automatically hide non-invoice pages (statement, remittance,
-- terms or cover — never invoice or other) on incoming files matched to that
-- vendor. Also records accepted per-page classifications on extractions and
-- whether an arrangement was created automatically by a vendor page rule.

ALTER TABLE extractions
    ADD COLUMN page_kinds jsonb CHECK (page_kinds IS NULL OR jsonb_typeof(page_kinds) = 'array');

ALTER TABLE document_arrangements
    ADD COLUMN by_rule boolean NOT NULL DEFAULT false;

CREATE TABLE vendor_page_rules (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL REFERENCES vendors(id),
    page_kind text NOT NULL CHECK (page_kind IN ('statement', 'remittance', 'terms', 'cover')),
    status text NOT NULL CHECK (status IN ('active', 'retired')),
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    retired_by text,
    retired_at timestamptz,
    CHECK (
        (status = 'active' AND retired_by IS NULL AND retired_at IS NULL)
        OR (status = 'retired' AND retired_by IS NOT NULL AND retired_at IS NOT NULL)
    )
);

CREATE UNIQUE INDEX vendor_page_rules_one_active
    ON vendor_page_rules (org_id, vendor_id, page_kind)
    WHERE status = 'active';
CREATE INDEX vendor_page_rules_by_vendor
    ON vendor_page_rules (org_id, vendor_id)
    WHERE status = 'active';

ALTER TABLE vendor_page_rules ENABLE ROW LEVEL SECURITY;
ALTER TABLE vendor_page_rules FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON vendor_page_rules
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
