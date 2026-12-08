ALTER TABLE documents NO FORCE ROW LEVEL SECURITY;
ALTER TABLE documents ADD COLUMN credit_id uuid;
ALTER TABLE documents ADD FOREIGN KEY (org_id, credit_id) REFERENCES vendor_credits(org_id, id);
ALTER TABLE documents DROP CONSTRAINT documents_check;
ALTER TABLE documents ADD CONSTRAINT documents_filing_target
    CHECK (num_nonnulls(bill_id, credit_id) = CASE WHEN status = 'filed' THEN 1 ELSE 0 END);
ALTER TABLE documents FORCE ROW LEVEL SECURITY;

CREATE INDEX vendor_credits_document ON vendor_credits(org_id, document_id) WHERE document_id IS NOT NULL;

-- File previously recorded memos under the same tenant isolation as a command.
DO $$
DECLARE company uuid;
BEGIN
    FOR company IN SELECT id FROM organizations LOOP
        PERFORM set_config('payvy.org_id', company::text, true);

        WITH first_credit AS (
            SELECT DISTINCT ON (document_id) document_id, id
            FROM vendor_credits
            WHERE org_id = company AND document_id IS NOT NULL AND voided_at IS NULL
            ORDER BY document_id, created_at, id
        )
        UPDATE documents AS d SET status = 'filed', credit_id = c.id
        FROM first_credit AS c
        CROSS JOIN LATERAL (
            SELECT answer, invoices FROM extractions
            WHERE org_id = company AND document_id = c.document_id AND status = 'read'
            ORDER BY created_at DESC, id LIMIT 1
        ) AS reading
        WHERE d.org_id = company AND d.id = c.document_id AND d.status = 'inbox'
          AND reading.answer->>'kind' IN ('statement', 'credit_memo')
          AND COALESCE(reading.answer->>'invoices', '[]') = '[]'
          AND COALESCE(reading.invoices, '[]'::jsonb) = '[]'::jsonb;
    END LOOP;
END $$;
