-- Vendor portal: invoice uploads (issue #182).
--
-- A file a vendor contact uploads becomes an ordinary inbox document with
-- `source = 'portal'`: stored in object storage, read, vendor-matched,
-- duplicate-checked and split like an emailed invoice. The document records
-- the vendor the contact signs in for (a hint the reading is checked
-- against, never a match on its own) and the contact who sent it. A
-- document split from it copies both, like `source` and `email_id`.
--
-- `portal_uploads` is the vendor's own list: every upload, what became of
-- it (received, a copy of a file already here, or not accepted by the
-- malware scan, which keeps the file out of storage and the inbox), and the
-- optional PO number the vendor typed, used only as a match hint. It also
-- counts uploads for the daily limit.
--
-- Uploads are a company setting, off by default, with a file size limit
-- (default 20 MB, at most the 25 MB any document may be) and a daily limit
-- per vendor (default 50).

-- Constraints over existing rows are checked as the table owner, which
-- forced row-level security would otherwise filter (as in 0066 and 0072).
ALTER TABLE documents NO FORCE ROW LEVEL SECURITY;
ALTER TABLE vendor_contacts NO FORCE ROW LEVEL SECURITY;

-- A contact, its vendor and its company, as one key: a document or upload
-- naming a contact names that contact's own vendor in that company.
ALTER TABLE vendor_contacts
    ADD CONSTRAINT vendor_contacts_org_vendor_id UNIQUE (org_id, vendor_id, id);

ALTER TABLE documents DROP CONSTRAINT documents_source_check;
ALTER TABLE documents ADD CONSTRAINT documents_source_check
    CHECK (source IN ('upload', 'email', 'portal'));

ALTER TABLE documents
    ADD COLUMN portal_vendor_id uuid,
    ADD COLUMN submitted_by_contact uuid,
    ADD CONSTRAINT documents_portal_source
        CHECK ((source = 'portal') = (portal_vendor_id IS NOT NULL AND submitted_by_contact IS NOT NULL)),
    ADD CONSTRAINT documents_portal_contact
        FOREIGN KEY (org_id, portal_vendor_id, submitted_by_contact)
        REFERENCES vendor_contacts (org_id, vendor_id, id);
CREATE INDEX documents_portal_vendor ON documents (org_id, portal_vendor_id)
    WHERE portal_vendor_id IS NOT NULL;

ALTER TABLE documents FORCE ROW LEVEL SECURITY;
ALTER TABLE vendor_contacts FORCE ROW LEVEL SECURITY;

ALTER TABLE portal_settings
    ADD COLUMN accept_uploads boolean NOT NULL DEFAULT false,
    ADD COLUMN upload_max_mb integer NOT NULL DEFAULT 20
        CHECK (upload_max_mb BETWEEN 1 AND 25),
    ADD COLUMN uploads_per_day integer NOT NULL DEFAULT 50
        CHECK (uploads_per_day BETWEEN 1 AND 500);

CREATE TABLE portal_uploads (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL,
    contact_id uuid NOT NULL,
    -- The document it became (received), or the earlier copy of the same
    -- file (duplicate). NULL when the scan refused it.
    document_id uuid,
    outcome text NOT NULL CHECK (outcome IN ('received', 'duplicate', 'rejected')),
    filename text NOT NULL CHECK (length(filename) BETWEEN 1 AND 200),
    size_bytes bigint NOT NULL CHECK (size_bytes > 0),
    sha256 text NOT NULL,
    po_number text CHECK (po_number IS NULL OR length(po_number) BETWEEN 1 AND 64),
    created_at timestamptz NOT NULL,
    CHECK ((outcome = 'rejected') = (document_id IS NULL)),
    FOREIGN KEY (org_id, vendor_id, contact_id)
        REFERENCES vendor_contacts (org_id, vendor_id, id),
    FOREIGN KEY (org_id, document_id) REFERENCES documents (org_id, id)
);
CREATE INDEX portal_uploads_vendor ON portal_uploads (org_id, vendor_id, created_at DESC);
CREATE INDEX portal_uploads_document ON portal_uploads (org_id, document_id)
    WHERE document_id IS NOT NULL;
ALTER TABLE portal_uploads ENABLE ROW LEVEL SECURITY;
ALTER TABLE portal_uploads FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON portal_uploads
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);
