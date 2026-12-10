-- A card charge may pay several bills (one-to-many via card_charge_bills,
-- sole source of truth), and a card receipt document files with the charge
-- it proves (documents.receipt_charge_id, one receipt per charge).

ALTER TABLE card_charges NO FORCE ROW LEVEL SECURITY;
ALTER TABLE bills NO FORCE ROW LEVEL SECURITY;
ALTER TABLE documents NO FORCE ROW LEVEL SECURITY;

CREATE UNIQUE INDEX IF NOT EXISTS card_charges_org_id ON card_charges (org_id, id);

CREATE TABLE card_charge_bills (
    org_id uuid NOT NULL REFERENCES organizations(id),
    charge_id uuid NOT NULL,
    bill_id uuid NOT NULL,
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    rule text NOT NULL CHECK (rule IN ('amount', 'person', 'set')),
    matched_by text NOT NULL,
    matched_at timestamptz NOT NULL,
    PRIMARY KEY (org_id, charge_id, bill_id),
    FOREIGN KEY (org_id, charge_id) REFERENCES card_charges(org_id, id) ON DELETE CASCADE,
    FOREIGN KEY (org_id, bill_id) REFERENCES bills(org_id, id)
);
-- A bill is paid by at most one live charge.
CREATE UNIQUE INDEX card_charge_bills_one_per_bill ON card_charge_bills (org_id, bill_id);
CREATE INDEX card_charge_bills_by_charge ON card_charge_bills (org_id, charge_id);

ALTER TABLE card_charge_bills ENABLE ROW LEVEL SECURITY;
ALTER TABLE card_charge_bills FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON card_charge_bills
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

-- Backfill every existing paired charge under tenant isolation.
DO $$
DECLARE company uuid;
BEGIN
    FOR company IN SELECT id FROM organizations LOOP
        PERFORM set_config('payvy.org_id', company::text, true);
        INSERT INTO card_charge_bills (org_id, charge_id, bill_id, amount_cents, rule, matched_by, matched_at)
        SELECT org_id, id, bill_id, amount_cents,
               COALESCE(rule, 'amount'),
               COALESCE(matched_by, 'bank'),
               COALESCE(matched_at, updated_at)
          FROM card_charges
         WHERE org_id = company AND bill_id IS NOT NULL AND amount_cents > 0
        ON CONFLICT DO NOTHING;
    END LOOP;
END $$;

-- Drop single-bill columns on card_charges so card_charge_bills is the sole source of truth.
DROP INDEX IF EXISTS card_charges_one_per_bill;
ALTER TABLE card_charges
    DROP COLUMN bill_id,
    DROP COLUMN rule,
    DROP COLUMN matched_by,
    DROP COLUMN matched_at;

-- Card receipt filing target on documents (same-org FK, unique per charge when set).
ALTER TABLE documents ADD COLUMN receipt_charge_id uuid;
ALTER TABLE documents ADD FOREIGN KEY (org_id, receipt_charge_id) REFERENCES card_charges(org_id, id);
ALTER TABLE documents DROP CONSTRAINT documents_filing_target;
ALTER TABLE documents ADD CONSTRAINT documents_filing_target
    CHECK (num_nonnulls(bill_id, credit_id, receipt_charge_id) = CASE WHEN status = 'filed' THEN 1 ELSE 0 END);
CREATE UNIQUE INDEX documents_one_receipt_per_charge
    ON documents (org_id, receipt_charge_id)
    WHERE receipt_charge_id IS NOT NULL;

ALTER TABLE documents FORCE ROW LEVEL SECURITY;
ALTER TABLE bills FORCE ROW LEVEL SECURITY;
ALTER TABLE card_charges FORCE ROW LEVEL SECURITY;
