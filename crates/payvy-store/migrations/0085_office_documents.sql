-- Word and Excel invoices (issue #239): the document row holds the
-- converted PDF; these columns record the original file the vendor sent.
-- The original's bytes live in object storage under a key derived from
-- `original_sha256` and `original_kind`, like every document.
--
-- All four are set together, only for a converted document. Duplicate
-- detection for a resent Office file is by the original's hash, so a
-- second copy is caught before it is converted again.

ALTER TABLE documents NO FORCE ROW LEVEL SECURITY;

ALTER TABLE documents
    ADD COLUMN original_kind text
        CHECK (original_kind IS NULL OR original_kind IN ('docx', 'xlsx')),
    ADD COLUMN original_sha256 text
        CHECK (original_sha256 IS NULL OR original_sha256 ~ '^[0-9a-f]{64}$'),
    ADD COLUMN original_filename text
        CHECK (original_filename IS NULL OR length(original_filename) BETWEEN 1 AND 200),
    ADD COLUMN original_size_bytes bigint
        CHECK (original_size_bytes IS NULL OR original_size_bytes > 0),
    ADD CONSTRAINT documents_original_all_or_none
        CHECK ((original_kind IS NULL) = (original_sha256 IS NULL)
           AND (original_kind IS NULL) = (original_filename IS NULL)
           AND (original_kind IS NULL) = (original_size_bytes IS NULL));

CREATE UNIQUE INDEX documents_original_hash
    ON documents (org_id, original_sha256)
    WHERE original_sha256 IS NOT NULL AND derived_from IS NULL;

ALTER TABLE documents FORCE ROW LEVEL SECURITY;
