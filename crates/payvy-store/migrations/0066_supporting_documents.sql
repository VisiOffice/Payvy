-- Upload and attach are separate commands. Backup uploaded for filing must not be auto-read between them.
ALTER TABLE documents ADD COLUMN supporting_upload boolean NOT NULL DEFAULT false;

ALTER TABLE documents NO FORCE ROW LEVEL SECURITY;
ALTER TABLE documents DROP CONSTRAINT documents_status_check;
ALTER TABLE documents ADD CONSTRAINT documents_status_check
    CHECK (status IN ('inbox', 'filed', 'trashed', 'split', 'supporting'));
ALTER TABLE documents FORCE ROW LEVEL SECURITY;

CREATE TABLE bill_supporting_documents (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    bill_id uuid NOT NULL,
    document_id uuid NOT NULL,
    added_by text NOT NULL,
    added_at timestamptz NOT NULL,
    note text CHECK (length(note) <= 240),
    removed_by text,
    removed_at timestamptz,
    CHECK ((removed_by IS NULL) = (removed_at IS NULL)),
    FOREIGN KEY (org_id, bill_id) REFERENCES bills(org_id, id),
    FOREIGN KEY (org_id, document_id) REFERENCES documents(org_id, id)
);
CREATE UNIQUE INDEX supporting_document_active ON bill_supporting_documents(document_id)
    WHERE removed_at IS NULL;
CREATE INDEX supporting_documents_bill ON bill_supporting_documents(bill_id, id);
ALTER TABLE bill_supporting_documents ENABLE ROW LEVEL SECURITY;
ALTER TABLE bill_supporting_documents FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON bill_supporting_documents
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);
