-- The period_rule vendor policy: which service period a bill belongs
-- to by its invoice date. Existing versions keep the default.
ALTER TABLE vendor_po_policies
    ADD COLUMN period_rule text NOT NULL DEFAULT 'invoice_date'
        CHECK (period_rule IN ('invoice_date', 'nearest_start'));
