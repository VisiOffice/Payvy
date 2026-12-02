-- Remittance emails to vendors: a company switch (off by default), a
-- per-vendor remittance address a person sets (never the vendor's
-- ordinary contact email, which agents and extraction can write), a
-- per-vendor override, a durable outbox row per payment however it was
-- made, and where a person's choice not to send one is kept until the
-- payment settles.

ALTER TABLE notification_settings
    ADD COLUMN remittances boolean NOT NULL DEFAULT false,
    ADD COLUMN remittance_reply_to text;

ALTER TABLE vendors
    ADD COLUMN remittance_email text,
    ADD COLUMN remittance_mode text NOT NULL DEFAULT 'follow'
        CHECK (remittance_mode IN ('follow', 'always', 'never'));

-- A person's "don't email a remittance for this payment", chosen at
-- release and honoured when the bank later reports the payment sent.
ALTER TABLE payments
    ADD COLUMN remittance_suppressed_by text;

-- The same choice when a person matches a card charge by hand; the
-- bill may not settle until it is released, so the charge keeps it.
ALTER TABLE card_charges
    ADD COLUMN remittance_suppressed_by text;

-- And the choice made at release, for a card charge that only pairs
-- with the bill afterwards: the bill keeps it until the charge settles.
ALTER TABLE bills
    ADD COLUMN remittance_suppressed_by text;

CREATE TABLE remittances (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    -- bank: the payments row; card: the card_charges row; outside: the
    -- outside-payment declaration, or the bill itself for bill.mark_paid.
    kind text NOT NULL CHECK (kind IN ('bank', 'card', 'outside')),
    source_id uuid NOT NULL,
    payment_id uuid REFERENCES payments(id),
    bill_id uuid NOT NULL REFERENCES bills(id),
    vendor_id uuid NOT NULL REFERENCES vendors(id),
    email text NOT NULL,
    bank_memo text,
    suppressed_by text,
    status text NOT NULL CHECK (status IN ('queued','sending','sent','logged','failed','unknown','cancelled')),
    attempts integer NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL,
    next_attempt_at timestamptz NOT NULL,
    attempted_at timestamptz,
    finished_at timestamptz,
    reason text,
    payment_later text CHECK (payment_later IN ('failed', 'returned')),
    UNIQUE (org_id, kind, source_id)
);
CREATE INDEX remittances_pending ON remittances (org_id, next_attempt_at, id) WHERE status IN ('queued','sending');
CREATE INDEX remittances_bill ON remittances (org_id, bill_id, created_at);
ALTER TABLE remittances ENABLE ROW LEVEL SECURITY;
ALTER TABLE remittances FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON remittances USING (org_id = current_setting('payvy.org_id', true)::uuid) WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);
