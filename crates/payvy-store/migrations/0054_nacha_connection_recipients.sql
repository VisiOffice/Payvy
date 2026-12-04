-- NACHA batch ACH file export (PR 2 of 3): paying connection configuration
-- (`nacha_originators`) and immutable encrypted vendor bank details
-- (`nacha_recipients`). Mercury connections remain unchanged and never store
-- account or routing numbers.

ALTER TABLE bank_connections DROP CONSTRAINT bank_connections_provider_check;
ALTER TABLE bank_connections ADD CONSTRAINT bank_connections_provider_check
    CHECK (provider IN ('mercury', 'rho', 'ramp', 'nacha'));

ALTER TABLE bank_connections DROP CONSTRAINT bank_connections_mode_check;
ALTER TABLE bank_connections ADD CONSTRAINT bank_connections_mode_check
    CHECK (mode IN ('request', 'direct', 'read_only', 'setup', 'file_export'));

ALTER TABLE bank_connections ADD CONSTRAINT bank_connections_nacha_mode_check
    CHECK ((provider = 'nacha') = (mode = 'file_export'));

CREATE TABLE nacha_originators (
    connection_id uuid PRIMARY KEY REFERENCES bank_connections(id),
    org_id uuid NOT NULL REFERENCES organizations(id),
    bank_name text NOT NULL,
    destination_routing text NOT NULL,
    odfi_routing text NOT NULL,
    immediate_origin_sealed bytea NOT NULL,
    immediate_origin_last_four text NOT NULL,
    company_id_sealed bytea NOT NULL,
    company_id_last_four text NOT NULL,
    company_name text NOT NULL,
    entry_description text NOT NULL DEFAULT 'VENDOR PAY',
    default_sec_code text NOT NULL DEFAULT 'CCD' CHECK (default_sec_code IN ('CCD', 'PPD')),
    line_ending text NOT NULL DEFAULT 'crlf' CHECK (line_ending IN ('crlf', 'lf')),
    balanced boolean NOT NULL DEFAULT false,
    offset_routing text,
    offset_account_sealed bytea,
    offset_account_last_four text,
    offset_account_type text CHECK (offset_account_type IN ('checking', 'savings')),
    include_addenda boolean NOT NULL DEFAULT false,
    CHECK (
        balanced = false
        OR (
            offset_routing IS NOT NULL
            AND offset_account_sealed IS NOT NULL
            AND offset_account_last_four IS NOT NULL
            AND offset_account_type IS NOT NULL
        )
    )
);

ALTER TABLE nacha_originators ENABLE ROW LEVEL SECURITY;
ALTER TABLE nacha_originators FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON nacha_originators
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

-- Vendor bank details for NACHA export. Rows are strictly immutable: changing
-- a vendor's bank details always inserts a new row and a new payee proposal
-- requiring fresh two-person acceptance.
CREATE TABLE nacha_recipients (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    connection_id uuid NOT NULL REFERENCES bank_connections(id),
    vendor_id uuid NOT NULL REFERENCES vendors(id),
    beneficiary_name text NOT NULL,
    routing_number text NOT NULL,
    account_number_sealed bytea NOT NULL,
    account_last_four text NOT NULL,
    account_type text NOT NULL CHECK (account_type IN ('checking', 'savings')),
    sec_code text NOT NULL CHECK (sec_code IN ('CCD', 'PPD')),
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    UNIQUE (org_id, id)
);

CREATE INDEX nacha_recipients_vendor ON nacha_recipients (org_id, vendor_id, created_at DESC);

CREATE FUNCTION prevent_nacha_recipient_mutation() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    RAISE EXCEPTION 'nacha_recipients rows are immutable; create a new recipient and propose it as a payee instead';
END;
$$;

CREATE TRIGGER nacha_recipients_immutable
    BEFORE UPDATE OR DELETE ON nacha_recipients
    FOR EACH ROW EXECUTE FUNCTION prevent_nacha_recipient_mutation();

ALTER TABLE nacha_recipients ENABLE ROW LEVEL SECURITY;
ALTER TABLE nacha_recipients FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON nacha_recipients
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
