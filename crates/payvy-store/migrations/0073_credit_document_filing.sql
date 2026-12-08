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
DECLARE
    company uuid;
    -- pg_c_utf8's alnum class covers Unicode Alphabetic and Decimal_Number.
    -- invoice_key also retains Letter_Number and Other_Number (Unicode 16.0.0).
    -- The adjacent SQL literals form one bracket expression.
    non_alphanumeric CONSTANT text := '[^[:alnum:]'
        '\u00B2-\u00B3\u00B9\u00BC-\u00BE\u09F4-\u09F9\u0B72-\u0B77\u0BF0-\u0BF2\u0C78-\u0C7E\u0D58-\u0D5E'
        '\u0D70-\u0D78\u0F2A-\u0F33\u1369-\u137C\u16EE-\u16F0\u17F0-\u17F9\u19DA\u2070\u2074-\u2079'
        '\u2080-\u2089\u2150-\u2182\u2185-\u2189\u2460-\u249B\u24EA-\u24FF\u2776-\u2793\u2CFD\u3007'
        '\u3021-\u3029\u3038-\u303A\u3192-\u3195\u3220-\u3229\u3248-\u324F\u3251-\u325F\u3280-\u3289'
        '\u32B1-\u32BF\uA6E6-\uA6EF\uA830-\uA835\U00010107-\U00010133\U00010140-\U00010178'
        '\U0001018A-\U0001018B\U000102E1-\U000102FB\U00010320-\U00010323\U00010341\U0001034A'
        '\U000103D1-\U000103D5\U00010858-\U0001085F\U00010879-\U0001087F\U000108A7-\U000108AF'
        '\U000108FB-\U000108FF\U00010916-\U0001091B\U000109BC-\U000109BD\U000109C0-\U000109CF'
        '\U000109D2-\U000109FF\U00010A40-\U00010A48\U00010A7D-\U00010A7E\U00010A9D-\U00010A9F'
        '\U00010AEB-\U00010AEF\U00010B58-\U00010B5F\U00010B78-\U00010B7F\U00010BA9-\U00010BAF'
        '\U00010CFA-\U00010CFF\U00010E60-\U00010E7E\U00010F1D-\U00010F26\U00010F51-\U00010F54'
        '\U00010FC5-\U00010FCB\U00011052-\U00011065\U000111E1-\U000111F4\U0001173A-\U0001173B'
        '\U000118EA-\U000118F2\U00011C5A-\U00011C6C\U00011FC0-\U00011FD4\U00012400-\U0001246E'
        '\U00016B5B-\U00016B61\U00016E80-\U00016E96\U0001D2C0-\U0001D2D3\U0001D2E0-\U0001D2F3'
        '\U0001D360-\U0001D378\U0001E8C7-\U0001E8CF\U0001EC71-\U0001ECAB\U0001ECAD-\U0001ECAF'
        '\U0001ECB1-\U0001ECB4\U0001ED01-\U0001ED2D\U0001ED2F-\U0001ED3D\U0001F100-\U0001F10C'
        ']';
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
            SELECT status, answer, invoices, draft, arrangement_version, page_kinds FROM extractions
            WHERE org_id = company AND document_id = c.document_id
            ORDER BY created_at DESC, id LIMIT 1
        ) AS reading
        LEFT JOIN LATERAL (
            SELECT version, pages FROM document_arrangements
            WHERE org_id = company AND document_id = c.document_id
            ORDER BY version DESC LIMIT 1
        ) AS arrangement ON true
        WHERE d.org_id = company AND d.id = c.document_id AND d.status = 'inbox'
          AND reading.status = 'read'
          AND reading.arrangement_version = COALESCE(arrangement.version, 0)
          AND reading.answer->>'kind' IN ('statement', 'credit_memo')
          AND COALESCE(reading.answer->>'invoices', '[]') = '[]'
          AND COALESCE(reading.invoices, '[]'::jsonb) = '[]'::jsonb
          AND NOT EXISTS (
              SELECT FROM jsonb_array_elements(reading.page_kinds) AS k
              WHERE k->>'kind' = 'invoice' AND (
                  arrangement.pages IS NULL OR EXISTS (
                      SELECT FROM jsonb_array_elements(arrangement.pages) AS p
                      WHERE p->'page' = k->'page' AND NOT COALESCE((p->>'hidden')::boolean, false)
                  )
              )
          )
          AND NOT EXISTS (
              SELECT FROM jsonb_array_elements(reading.draft->'credit_drafts') AS memo
              -- invoice_key strips leading zeros per digit run before dropping punctuation.
              CROSS JOIN LATERAL (SELECT memo->>'credit_number' AS number) AS printed
              CROSS JOIN LATERAL (SELECT upper(regexp_replace(
                  regexp_replace(number COLLATE pg_c_utf8, '(?<![0-9])0+', '', 'g'),
                  non_alphanumeric, '', 'g') COLLATE "und-x-icu") AS normalized) AS key
              WHERE NOT EXISTS (
                  SELECT FROM vendor_credits v
                  WHERE v.org_id = company AND v.document_id = d.id AND v.voided_at IS NULL
                    AND (v.credit_number = number OR (unicode_assigned(number) AND
                        v.credit_key = COALESCE(NULLIF(normalized, ''), CASE WHEN number LIKE '%0%' THEN '0' END)))
              )
          );
    END LOOP;
END $$;
