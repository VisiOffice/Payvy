-- Third customer funding level ('held': secured, not yet settled), the
-- pinned PO policy `funding_counts` (settled | held) on company default
-- or per-vendor policy versions, and append-only recall facts for
-- per-bill card releases whose PO funding dropped before a charge.

ALTER TABLE po_funding DROP CONSTRAINT po_funding_status_check;
ALTER TABLE po_funding ADD CONSTRAINT po_funding_status_check
    CHECK (status IN ('full', 'held', 'partial'));

ALTER TABLE vendor_po_policies
    ADD COLUMN funding_counts text NOT NULL DEFAULT 'settled'
        CHECK (funding_counts IN ('settled', 'held'));

-- Company default PO policies carry vendor_id IS NULL, versioned and
-- pinned on bills the same way per-vendor policies are.
ALTER TABLE vendor_po_policies ALTER COLUMN vendor_id DROP NOT NULL;
ALTER TABLE vendor_po_policies DROP CONSTRAINT vendor_po_policies_org_id_vendor_id_version_key;
CREATE UNIQUE INDEX vendor_po_policies_version
    ON vendor_po_policies (org_id, coalesce(vendor_id, '00000000-0000-0000-0000-000000000000'), version);
DROP INDEX vendor_po_policies_one_active;
CREATE UNIQUE INDEX vendor_po_policies_one_active
    ON vendor_po_policies (org_id, coalesce(vendor_id, '00000000-0000-0000-0000-000000000000'))
    WHERE status = 'active';

-- Append-only facts recording when a bill's per-bill card room was
-- recalled because PO customer funding dropped below its pinned policy
-- before the vendor charged. Where a bill stands remains derived by
-- workflow::evaluate, never stored.
CREATE TABLE card_funding_recalls (
    id uuid PRIMARY KEY,
    seq bigint GENERATED ALWAYS AS IDENTITY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    bill_id uuid NOT NULL,
    vendor_card_id uuid NOT NULL,
    po_id uuid NOT NULL,
    po_number text NOT NULL,
    funding_id uuid NOT NULL REFERENCES po_funding(id),
    prior_card_funding_seq bigint NOT NULL DEFAULT 0,
    reason text NOT NULL,
    recalled_by text NOT NULL,
    recalled_at timestamptz NOT NULL,
    FOREIGN KEY (org_id, bill_id) REFERENCES bills(org_id, id),
    FOREIGN KEY (org_id, vendor_card_id) REFERENCES vendor_cards(org_id, id),
    FOREIGN KEY (org_id, po_id) REFERENCES purchase_orders(org_id, id)
);
CREATE INDEX card_funding_recalls_bill
    ON card_funding_recalls (org_id, bill_id, seq DESC);

ALTER TABLE card_funding_recalls ENABLE ROW LEVEL SECURITY;
ALTER TABLE card_funding_recalls FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON card_funding_recalls
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
