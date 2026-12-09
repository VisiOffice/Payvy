-- Several paying banks at once (#242). A company may keep more than one live
-- paying connection (say Mercury and Airwallex), one of them the default.
-- Each vendor may have one accepted payee per connection and an optional
-- preferred bank. Re-connecting the *same* account still retires the old
-- row (one live paying connection per account); read-only connections are
-- unchanged (one per provider).

-- The backfill and the new key's validation read every company's rows.
ALTER TABLE bank_connections NO FORCE ROW LEVEL SECURITY;
ALTER TABLE vendors NO FORCE ROW LEVEL SECURITY;

DROP INDEX bank_connections_one_live_paying;
CREATE UNIQUE INDEX bank_connections_one_live_per_account
    ON bank_connections (org_id, provider, environment, account_id)
    WHERE retired_at IS NULL AND mode <> 'read_only';

-- The default paying bank: at most one per company, always a live paying
-- connection (retiring one clears it in the same statement).
ALTER TABLE bank_connections
    ADD COLUMN is_default boolean NOT NULL DEFAULT false,
    ADD CONSTRAINT bank_connections_default_is_live_paying
        CHECK (NOT is_default OR (retired_at IS NULL AND mode <> 'read_only'));
CREATE UNIQUE INDEX bank_connections_one_default
    ON bank_connections (org_id) WHERE is_default;

-- Each company's live paying connection (there was at most one) becomes
-- its default.
UPDATE bank_connections SET is_default = true
 WHERE retired_at IS NULL AND mode <> 'read_only';

-- One accepted payee per vendor per connection, instead of per vendor.
DROP INDEX vendor_payees_one_active;
CREATE UNIQUE INDEX vendor_payees_one_active_per_connection
    ON vendor_payees (org_id, vendor_id, connection_id) WHERE status = 'active';

-- The bank a vendor is paid through when it has a payee there. Cleared by
-- Payvy when that connection is disconnected or replaced. The composite key
-- keeps it inside the vendor's own company; vendors keeps its RLS policy.
ALTER TABLE vendors
    ADD COLUMN preferred_connection_id uuid,
    ADD CONSTRAINT vendors_preferred_connection_fk
        FOREIGN KEY (org_id, preferred_connection_id)
        REFERENCES bank_connections (org_id, id);

ALTER TABLE vendors FORCE ROW LEVEL SECURITY;
ALTER TABLE bank_connections FORCE ROW LEVEL SECURITY;
