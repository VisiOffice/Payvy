-- Customer funding recorded on a purchase order (docs/purchase-orders.md):
-- the customer has paid, in full or in part, for what this PO covers.
-- Recorded by the system that sent the PO (by its caller's event_key) or
-- by a person; a PO is funded when a live row says 'full'. Customer
-- amounts are never compared with PO or bill amounts.
CREATE TABLE po_funding (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    po_id uuid NOT NULL REFERENCES purchase_orders(id),
    event_key text NOT NULL CHECK (char_length(event_key) BETWEEN 1 AND 120),
    status text NOT NULL CHECK (status IN ('full', 'partial')),
    received_cents bigint NOT NULL CHECK (received_cents > 0),
    due_cents bigint CHECK (due_cents IS NULL OR due_cents > 0),
    funded_on date NOT NULL,
    method text CHECK (method IS NULL OR method IN ('card', 'check', 'ach', 'wire', 'cash', 'other')),
    reference text CHECK (reference IS NULL OR char_length(reference) <= 64),
    note text,
    recorded_by text NOT NULL,
    recorded_at timestamptz NOT NULL,
    -- When an update last took this row from full to partial: like a
    -- withdrawal, the moment it stopped funding the PO.
    downgraded_at timestamptz,
    withdrawn_by text,
    withdrawn_at timestamptz,
    withdrawn_reason text,
    CHECK ((withdrawn_by IS NULL) = (withdrawn_at IS NULL)),
    CHECK (withdrawn_by IS NULL OR withdrawn_reason IS NOT NULL)
);
CREATE UNIQUE INDEX po_funding_key ON po_funding (org_id, po_id, event_key);
CREATE INDEX po_funding_by_po ON po_funding (org_id, po_id, recorded_at);

ALTER TABLE po_funding ENABLE ROW LEVEL SECURITY;
ALTER TABLE po_funding FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON po_funding
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
