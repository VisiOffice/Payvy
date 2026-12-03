-- Several cards per vendor, scoped to purchase orders (docs/cards.md).
-- A card is the vendor's general card (existing rows: general) or is
-- scoped to purchase orders through vendor_card_pos. Still one vendor
-- per card, now at most one active general card per vendor and at most
-- one active card per purchase order.

DROP INDEX vendor_cards_one_per_vendor;

ALTER TABLE vendor_cards
    ADD COLUMN general boolean NOT NULL DEFAULT true;

CREATE UNIQUE INDEX vendor_cards_one_general_per_vendor
    ON vendor_cards (org_id, vendor_id) WHERE status = 'active' AND general;

CREATE TABLE vendor_card_pos (
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_card_id uuid NOT NULL REFERENCES vendor_cards(id),
    po_id uuid NOT NULL REFERENCES purchase_orders(id),
    PRIMARY KEY (vendor_card_id, po_id)
);
-- At most one card per purchase order: a removed card's link rows are
-- deleted with it (its scope stays in the events), so this plain
-- unique index is the at-most-one-active rule.
CREATE UNIQUE INDEX vendor_card_pos_one_card_per_po
    ON vendor_card_pos (org_id, po_id);

ALTER TABLE vendor_card_pos ENABLE ROW LEVEL SECURITY;
ALTER TABLE vendor_card_pos FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON vendor_card_pos
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
