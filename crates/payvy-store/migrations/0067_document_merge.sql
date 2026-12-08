-- A consumed document points at the immutable arrangement version that received its pages.
ALTER TABLE documents NO FORCE ROW LEVEL SECURITY;
ALTER TABLE documents DROP CONSTRAINT documents_status_check;
ALTER TABLE documents ADD CONSTRAINT documents_status_check
    CHECK (status IN ('inbox', 'filed', 'trashed', 'split', 'supporting', 'merged'));
ALTER TABLE documents ADD COLUMN merged_into uuid;
ALTER TABLE documents ADD COLUMN merge_version integer;
ALTER TABLE documents ADD CHECK ((status = 'merged') = (merged_into IS NOT NULL)
    AND (merged_into IS NULL) = (merge_version IS NULL));
ALTER TABLE documents ADD FOREIGN KEY (org_id, merged_into) REFERENCES documents(org_id,id);
ALTER TABLE documents ADD FOREIGN KEY (merged_into, merge_version)
    REFERENCES document_arrangements(document_id,version);
CREATE UNIQUE INDEX documents_merge_order ON documents(merged_into, merge_version) WHERE merged_into IS NOT NULL;
ALTER TABLE documents FORCE ROW LEVEL SECURITY;
