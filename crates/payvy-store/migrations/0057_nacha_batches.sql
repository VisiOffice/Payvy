-- NACHA batch ACH file export: exported batches, single-use download tickets,
-- and the `'exported'` payment status with `payments.nacha_batch_id`.
--
-- Batch status is NEVER stored as a column: it is derived from `cancelled_at`
-- and the member rows' `payments.status` via `payvy_domain::nacha::BatchStatus::derive`.

CREATE TABLE nacha_batches (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    connection_id uuid NOT NULL REFERENCES bank_connections(id),
    creation_date date NOT NULL,
    file_id_modifier char(1) NOT NULL CHECK (file_id_modifier ~ '^[A-Z0-9]$'),
    effective_date date NOT NULL,
    bill_count integer NOT NULL CHECK (bill_count BETWEEN 1 AND 500),
    total_cents bigint NOT NULL CHECK (total_cents > 0),
    filename text NOT NULL,
    sha256 text NOT NULL,
    -- Sealed .ach bytes via BankVault; cleared 14 days after `closed_at` while
    -- keeping `sha256`, totals, and audit metadata forever.
    file_sealed bytea,
    file_purged_at timestamptz,
    download_count integer NOT NULL DEFAULT 0 CHECK (download_count >= 0),
    downloaded_at timestamptz,
    downloaded_by text,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    -- Set when the batch is cancelled or its last `'exported'` payment settles
    -- or returns; drives the 14-day file purge timer.
    closed_at timestamptz,
    settled_by text,
    settled_at timestamptz,
    cancelled_by text,
    cancelled_at timestamptz,
    cancel_reason text,
    CHECK (file_sealed IS NOT NULL OR (closed_at IS NOT NULL AND file_purged_at IS NOT NULL)),
    UNIQUE (org_id, connection_id, creation_date, file_id_modifier),
    UNIQUE (org_id, id)
);

CREATE INDEX nacha_batches_org_created
    ON nacha_batches (org_id, created_at DESC);

CREATE INDEX nacha_batches_purgeable
    ON nacha_batches (org_id, closed_at)
    WHERE closed_at IS NOT NULL AND file_sealed IS NOT NULL;

CREATE TABLE nacha_download_tickets (
    token_hash text PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    batch_id uuid NOT NULL,
    actor text NOT NULL,
    expires_at timestamptz NOT NULL,
    used_at timestamptz,
    FOREIGN KEY (org_id, batch_id) REFERENCES nacha_batches (org_id, id)
);

CREATE INDEX nacha_download_tickets_expires
    ON nacha_download_tickets (org_id, expires_at)
    WHERE used_at IS NULL;

ALTER TABLE nacha_batches ENABLE ROW LEVEL SECURITY;
ALTER TABLE nacha_batches FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON nacha_batches
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

ALTER TABLE nacha_download_tickets ENABLE ROW LEVEL SECURITY;
ALTER TABLE nacha_download_tickets FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON nacha_download_tickets
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

-- Upgrade `payments` RLS policy to the safe `current_setting(..., true)` form
-- so adding the composite FK below does not fail when `payvy.org_id` is unset
-- during migration.
DROP POLICY org_isolation ON payments;
CREATE POLICY org_isolation ON payments
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

-- Widen `payments` to hold exported NACHA batch entries.
ALTER TABLE payments ADD COLUMN nacha_batch_id uuid;
ALTER TABLE payments ADD CONSTRAINT payments_nacha_batch_fk
    FOREIGN KEY (org_id, nacha_batch_id) REFERENCES nacha_batches (org_id, id);
ALTER TABLE payments ADD CONSTRAINT payments_group_or_nacha_exclusive
    CHECK (group_id IS NULL OR nacha_batch_id IS NULL);

CREATE INDEX payments_nacha_batch
    ON payments (org_id, nacha_batch_id)
    WHERE nacha_batch_id IS NOT NULL;

ALTER TABLE payments DROP CONSTRAINT payments_status_check;
ALTER TABLE payments ADD CONSTRAINT payments_status_check
    CHECK (status IN ('submitting', 'awaiting_bank_approval', 'pending', 'exported', 'sent',
                      'failed', 'cancelled', 'rejected', 'returned'));

DROP INDEX payments_one_live;
CREATE UNIQUE INDEX payments_one_live ON payments (bill_id)
    WHERE status IN ('submitting', 'awaiting_bank_approval', 'pending', 'exported', 'sent');

DROP INDEX payments_open;
CREATE INDEX payments_open ON payments (org_id, checked_at)
    WHERE nacha_batch_id IS NULL
      AND status IN ('submitting', 'awaiting_bank_approval', 'pending', 'sent');
