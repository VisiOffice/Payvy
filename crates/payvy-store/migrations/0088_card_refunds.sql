-- Refunds (credits) on a per-bill card are recorded as history-only
-- card_charges rows with a negative amount, so the yearly limit can
-- subtract them from its offsets (docs/cards.md). Charges stay positive;
-- only the sign distinguishes a credit, and history-only rows are never
-- matched, listed or shown.
ALTER TABLE card_charges DROP CONSTRAINT card_charges_amount_cents_check;
ALTER TABLE card_charges ADD CONSTRAINT card_charges_amount_cents_check
    CHECK (amount_cents <> 0);
