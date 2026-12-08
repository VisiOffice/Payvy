-- Vendor documents: W-9, W-8, certificates of insurance and other vendor paperwork
-- (docs/vendor-documents.md). Extends the vendor_documents table introduced in 0049
-- with acceptance/rejection/superseding lifecycle, expiry dates, and source document
-- linkage; adds vendor_document_requests and sealed vendor_tax_ids.

-- A document uploaded for vendor paperwork stays out of the invoice inbox and reader.
-- Keep FORCE RLS off on documents until vendor_documents' FK to documents is added below.
ALTER TABLE documents NO FORCE ROW LEVEL SECURITY;
ALTER TABLE documents DROP CONSTRAINT documents_status_check;
ALTER TABLE documents ADD CONSTRAINT documents_status_check
    CHECK (status IN ('inbox', 'filed', 'trashed', 'split', 'supporting', 'merged', 'vendor_document'));

-- Extend vendor_documents (created in 0049_request_workflows.sql) with lifecycle,
-- expiry, optional link to the uploaded documents row, and soft removal.
ALTER TABLE vendor_documents NO FORCE ROW LEVEL SECURITY;

ALTER TABLE vendor_documents
    ADD CONSTRAINT vendor_documents_org_id_id_key UNIQUE (org_id, id);

ALTER TABLE vendor_documents
    ADD COLUMN document_id uuid,
    ADD COLUMN expires_on date,
    ADD COLUMN note text CHECK (note IS NULL OR length(note) <= 500),
    ADD COLUMN status text NOT NULL DEFAULT 'submitted'
        CHECK (status IN ('submitted', 'accepted', 'rejected', 'superseded')),
    ADD COLUMN accepted_by text,
    ADD COLUMN accepted_at timestamptz,
    ADD COLUMN rejected_by text,
    ADD COLUMN rejected_at timestamptz,
    ADD COLUMN rejection_reason text
        CHECK (rejection_reason IS NULL OR length(btrim(rejection_reason)) BETWEEN 1 AND 500),
    ADD COLUMN superseded_by uuid,
    ADD COLUMN superseded_at timestamptz,
    ADD COLUMN removed_by text,
    ADD COLUMN removed_at timestamptz;

ALTER TABLE vendor_documents
    ADD FOREIGN KEY (org_id, document_id) REFERENCES documents (org_id, id),
    ADD FOREIGN KEY (org_id, superseded_by) REFERENCES vendor_documents (org_id, id),
    ADD CHECK (
        (status = 'submitted'
            AND accepted_by IS NULL AND accepted_at IS NULL
            AND rejected_by IS NULL AND rejected_at IS NULL AND rejection_reason IS NULL
            AND superseded_by IS NULL AND superseded_at IS NULL)
        OR (status = 'accepted'
            AND accepted_by IS NOT NULL AND accepted_at IS NOT NULL
            AND rejected_by IS NULL AND rejected_at IS NULL AND rejection_reason IS NULL
            AND superseded_by IS NULL AND superseded_at IS NULL)
        OR (status = 'rejected'
            AND rejected_by IS NOT NULL AND rejected_at IS NOT NULL AND rejection_reason IS NOT NULL
            AND accepted_by IS NULL AND accepted_at IS NULL
            AND superseded_by IS NULL AND superseded_at IS NULL)
        OR (status = 'superseded'
            AND accepted_by IS NOT NULL AND accepted_at IS NOT NULL
            AND superseded_by IS NOT NULL AND superseded_at IS NOT NULL
            AND rejected_by IS NULL AND rejected_at IS NULL AND rejection_reason IS NULL)
    ),
    ADD CHECK ((removed_by IS NULL) = (removed_at IS NULL));

-- At most one active accepted document per vendor and kind; accepting a newer one
-- supersedes the previous row while keeping its history.
CREATE UNIQUE INDEX vendor_documents_one_accepted
    ON vendor_documents (org_id, vendor_id, kind)
    WHERE vendor_id IS NOT NULL AND status = 'accepted' AND removed_at IS NULL;

-- An uploaded documents row can back at most one live vendor document at a time.
CREATE UNIQUE INDEX vendor_documents_one_live_source
    ON vendor_documents (org_id, document_id)
    WHERE document_id IS NOT NULL AND removed_at IS NULL;

-- Fast lookup for expiry queries (accepted, live documents with an expiry date).
CREATE INDEX vendor_documents_expiring
    ON vendor_documents (org_id, expires_on)
    WHERE vendor_id IS NOT NULL AND status = 'accepted' AND removed_at IS NULL AND expires_on IS NOT NULL;

ALTER TABLE vendor_documents FORCE ROW LEVEL SECURITY;
ALTER TABLE documents FORCE ROW LEVEL SECURITY;

-- Requests for paperwork from a vendor. Fulfilled when an accepted document
-- matching the requested kind is filed on the vendor.
CREATE TABLE vendor_document_requests (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('w9', 'w8', 'order_form', 'sow', 'contract', 'coi', 'other')),
    due_on date,
    note text CHECK (note IS NULL OR length(note) <= 500),
    status text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'fulfilled', 'cancelled')),
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    fulfilled_by_document_id uuid,
    fulfilled_at timestamptz,
    cancelled_by text,
    cancelled_at timestamptz,
    UNIQUE (org_id, id),
    FOREIGN KEY (org_id, vendor_id) REFERENCES vendors (org_id, id),
    FOREIGN KEY (org_id, fulfilled_by_document_id) REFERENCES vendor_documents (org_id, id),
    CHECK (
        (status = 'open'
            AND fulfilled_by_document_id IS NULL AND fulfilled_at IS NULL
            AND cancelled_by IS NULL AND cancelled_at IS NULL)
        OR (status = 'fulfilled'
            AND fulfilled_by_document_id IS NOT NULL AND fulfilled_at IS NOT NULL
            AND cancelled_by IS NULL AND cancelled_at IS NULL)
        OR (status = 'cancelled'
            AND cancelled_by IS NOT NULL AND cancelled_at IS NOT NULL
            AND fulfilled_by_document_id IS NULL AND fulfilled_at IS NULL)
    )
);

CREATE UNIQUE INDEX vendor_document_requests_one_open
    ON vendor_document_requests (org_id, vendor_id, kind)
    WHERE status = 'open';

CREATE INDEX vendor_document_requests_by_vendor
    ON vendor_document_requests (org_id, vendor_id, created_at DESC);

-- Sealed vendor taxpayer IDs (EIN/SSN). Ciphertext is sealed under PAYVY_SECRETS_KEY
-- with AAD bound to org_id and vendor_id; only tin_type and tin_last4 are ever shown.
CREATE TABLE vendor_tax_ids (
    vendor_id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    tin_type text NOT NULL CHECK (tin_type IN ('ein', 'ssn')),
    tin_last4 text NOT NULL CHECK (tin_last4 ~ '^[0-9]{4}$'),
    tin_sealed bytea NOT NULL,
    source_document_id uuid,
    updated_by text NOT NULL,
    updated_at timestamptz NOT NULL,
    FOREIGN KEY (org_id, vendor_id) REFERENCES vendors (org_id, id),
    FOREIGN KEY (org_id, source_document_id) REFERENCES vendor_documents (org_id, id)
);

DO $$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['vendor_document_requests', 'vendor_tax_ids'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY org_isolation ON %I '
            'USING (org_id = NULLIF(current_setting(''payvy.org_id'', true), '''')::uuid) '
            'WITH CHECK (org_id = NULLIF(current_setting(''payvy.org_id'', true), '''')::uuid)',
            t
        );
    END LOOP;
END $$;
