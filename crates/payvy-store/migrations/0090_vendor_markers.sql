-- Vendor markers: phrases a person chose from an invoice (or a printed vendor
-- name that didn't match on its own) so future invoices printing the same
-- phrase match that vendor plainly at High confidence.
CREATE TABLE vendor_markers (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL REFERENCES vendors(id),
    quote text NOT NULL,
    key text NOT NULL,
    document_id uuid NOT NULL REFERENCES documents(id),
    page integer CHECK (page IS NULL OR page > 0),
    source text NOT NULL CHECK (source IN ('person_selected', 'printed_name')),
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    retired_by text,
    retired_at timestamptz,
    retired_reason text,
    CHECK ((retired_at IS NULL) = (retired_by IS NULL)),
    CHECK (retired_at IS NULL OR (retired_reason IS NOT NULL AND length(btrim(retired_reason)) > 0))
);

-- One live marker key can never name two vendors in the same company.
CREATE UNIQUE INDEX vendor_markers_live_key
    ON vendor_markers (org_id, key)
    WHERE retired_at IS NULL;

CREATE INDEX vendor_markers_by_vendor
    ON vendor_markers (org_id, vendor_id, created_at)
    WHERE retired_at IS NULL;

ALTER TABLE vendor_markers ENABLE ROW LEVEL SECURITY;
ALTER TABLE vendor_markers FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON vendor_markers
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
