-- Disputing part of a bill (docs/disputes.md): the bill keeps the
-- invoiced amount; what Payvy pays is derived. At most one open
-- dispute per bill.

CREATE TABLE bill_disputes (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    bill_id uuid NOT NULL REFERENCES bills(id),
    disputed_cents bigint NOT NULL CHECK (disputed_cents > 0),
    reason text NOT NULL,
    evidence_document_id uuid REFERENCES documents(id),
    status text NOT NULL CHECK (status IN ('open', 'closed')),
    outcome text CHECK (outcome IN ('withdrawn', 'corrected', 'credited', 'written_off')),
    note text,
    opened_by text NOT NULL,
    opened_at timestamptz NOT NULL,
    closed_by text,
    closed_at timestamptz,
    -- The bill made for the withheld part when the dispute was withdrawn
    -- after this bill had been paid short.
    remainder_bill_id uuid REFERENCES bills(id),
    CHECK ((status = 'open') = (outcome IS NULL))
);
CREATE UNIQUE INDEX bill_disputes_one_open_per_bill
    ON bill_disputes (org_id, bill_id) WHERE status = 'open';
CREATE INDEX bill_disputes_bill ON bill_disputes (org_id, bill_id, opened_at);
ALTER TABLE bill_disputes ENABLE ROW LEVEL SECURITY;
ALTER TABLE bill_disputes FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON bill_disputes
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
