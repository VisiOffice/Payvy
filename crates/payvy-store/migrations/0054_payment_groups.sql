-- Paying several bills to one vendor as one bank payment
-- (docs/payments.md). Every bill keeps its own payments row; several
-- rows can share one instruction to the bank, the payment group. The
-- group is what the bank is told and what it answers about; member rows
-- mirror its status. A payment with no group behaves exactly as before.
CREATE TABLE payment_groups (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    connection_id uuid NOT NULL REFERENCES bank_connections(id),
    payee_id uuid NOT NULL REFERENCES vendor_payees(id),
    vendor_id uuid NOT NULL REFERENCES vendors(id),
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    method text NOT NULL,
    idempotency_key text NOT NULL,
    request_id text,
    transaction_id text,
    link text,
    status text NOT NULL CHECK (status IN ('submitting', 'awaiting_bank_approval', 'pending', 'sent',
                                            'failed', 'cancelled', 'rejected', 'returned')),
    failure text,
    -- The person's release-time choice not to email a remittance.
    remittance_suppressed_by text,
    created_at timestamptz NOT NULL,
    created_by text NOT NULL,
    updated_at timestamptz NOT NULL,
    checked_at timestamptz NOT NULL,
    UNIQUE (org_id, idempotency_key)
);
CREATE INDEX payment_groups_open ON payment_groups (org_id, checked_at)
    WHERE status IN ('submitting', 'awaiting_bank_approval', 'pending', 'sent');

ALTER TABLE payment_groups ENABLE ROW LEVEL SECURITY;
ALTER TABLE payment_groups FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON payment_groups
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

ALTER TABLE payments ADD COLUMN group_id uuid REFERENCES payment_groups(id);
CREATE INDEX payments_group ON payments (group_id) WHERE group_id IS NOT NULL;

-- One remittance row can belong to a whole group (its bill_id is the
-- group's first bill, kept for the existing per-bill reads).
ALTER TABLE remittances ADD COLUMN group_id uuid REFERENCES payment_groups(id);
