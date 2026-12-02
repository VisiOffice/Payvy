-- Phase 2 of PO matching: per-vendor matching policy (plain / suggest / auto)
-- and durable suggestions produced when a model locates printed text on an invoice.

ALTER TABLE vendor_po_policies
    ADD COLUMN matching text NOT NULL DEFAULT 'suggest'
    CHECK (matching IN ('plain', 'suggest', 'auto'));

CREATE TABLE po_match_suggestions (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    bill_id uuid NOT NULL REFERENCES bills(id),
    po_id uuid REFERENCES purchase_orders(id),
    verified boolean NOT NULL DEFAULT false,
    evidence jsonb NOT NULL DEFAULT '[]'::jsonb,
    reason text,
    status text NOT NULL CHECK (status IN ('open', 'applied', 'accepted', 'rejected', 'superseded')),
    decided_by text,
    decided_at timestamptz,
    decision_reason text,
    chosen_po_id uuid REFERENCES purchase_orders(id),
    candidate_fingerprint text NOT NULL,
    provider text,
    model text,
    reading_id uuid REFERENCES extractions(id),
    error text,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL
);

CREATE INDEX po_match_suggestions_bill
    ON po_match_suggestions (org_id, bill_id, created_at DESC);
CREATE UNIQUE INDEX po_match_suggestions_one_open
    ON po_match_suggestions (org_id, bill_id) WHERE status = 'open';

ALTER TABLE po_match_suggestions ENABLE ROW LEVEL SECURITY;
ALTER TABLE po_match_suggestions FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON po_match_suggestions
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
