-- Airwallex Issuing cards on file (#270):
-- 1. Allow Airwallex's `all_time` (and other standard) intervals in `card_fundings.old_interval`.
-- 2. Track whether an Airwallex key can read cards and store only the ID of its READY DELEGATE cardholder.
-- 3. Store the last sync cursor timestamp per card for Airwallex `card.sync`.

ALTER TABLE card_fundings DROP CONSTRAINT card_fundings_old_interval_check;
ALTER TABLE card_fundings ADD CONSTRAINT card_fundings_old_interval_check
    CHECK (old_interval IN ('per_transaction', 'daily', 'weekly', 'monthly', 'quarterly', 'yearly', 'all_time'));

ALTER TABLE airwallex_connections
    ADD COLUMN can_cards boolean NOT NULL DEFAULT false,
    ADD COLUMN delegate_cardholder_id text;

ALTER TABLE vendor_cards
    ADD COLUMN last_synced_at timestamptz;
