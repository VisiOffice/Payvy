-- Airwallex as a paying bank (#209, #210). A connection pays from the
-- company's own USD wallet and can also read balances and transactions.
-- Client ID and API key are sealed together in bank_connections.token_sealed
-- (PAYVY_SECRETS_KEY, bound to org and connection); nothing here is secret.

ALTER TABLE bank_connections DROP CONSTRAINT bank_connections_provider_check;
ALTER TABLE bank_connections ADD CONSTRAINT bank_connections_provider_check
    CHECK (provider IN ('mercury', 'rho', 'ramp', 'nacha', 'airwallex'));

ALTER TABLE bank_connections DROP CONSTRAINT bank_connections_mode_check;
ALTER TABLE bank_connections ADD CONSTRAINT bank_connections_mode_check
    CHECK (mode IN ('request', 'direct', 'read_only', 'setup', 'file_export', 'api'));

ALTER TABLE bank_connections ADD CONSTRAINT bank_connections_airwallex_mode_check
    CHECK ((provider = 'airwallex') = (mode = 'api'));

-- What the key was seen to do. Read abilities are probed on connect and on
-- a token replacement; creating a transfer can't be probed without making
-- one, so it is 'unknown' until Airwallex first answers a transfer. Approval
-- is what the latest created transfer showed: IN_APPROVAL means the
-- company's Airwallex sends API transfers through its approval workflow.
CREATE TABLE airwallex_connections (
    connection_id uuid PRIMARY KEY REFERENCES bank_connections(id),
    org_id uuid NOT NULL REFERENCES organizations(id),
    login_as text,
    can_balances boolean NOT NULL,
    can_transactions boolean NOT NULL,
    can_beneficiaries boolean NOT NULL,
    transfers text NOT NULL DEFAULT 'unknown'
        CHECK (transfers IN ('unknown', 'allowed', 'refused')),
    approval text NOT NULL DEFAULT 'unknown'
        CHECK (approval IN ('unknown', 'on', 'off')),
    -- The last transfer status Payvy didn't recognise, if any: it changed
    -- nothing and is shown so a person looks.
    unknown_status text,
    unknown_status_at timestamptz,
    checked_at timestamptz NOT NULL
);
ALTER TABLE airwallex_connections ENABLE ROW LEVEL SECURITY;
ALTER TABLE airwallex_connections FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON airwallex_connections
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);

-- The destination a person accepted, as the bank's fingerprint of it
-- (country, currency, rail, routing, account). Release re-reads the
-- beneficiary and refuses when it differs.
ALTER TABLE vendor_payees ADD COLUMN destination_fingerprint text;

ALTER TABLE vendor_payees DROP CONSTRAINT vendor_payees_method_check;
ALTER TABLE vendor_payees ADD CONSTRAINT vendor_payees_method_check
    CHECK (method IN ('ach', 'check', 'domestic_wire', 'real_time_payment', 'fednow'));

-- The bank's own word for where a payment stands (Airwallex: SENT,
-- OVERDUE, ...), when it says more than Payvy's status does.
ALTER TABLE payments ADD COLUMN bank_status text;
ALTER TABLE payment_groups ADD COLUMN bank_status text;
