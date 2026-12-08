CREATE TABLE vendor_credits (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL,
    credit_number text NOT NULL,
    credit_key text NOT NULL CHECK (credit_key <> ''),
    credit_date date NOT NULL,
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    names_invoice_number text,
    document_id uuid,
    memo text,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    voided_at timestamptz,
    voided_by text,
    void_reason text,
    CHECK ((voided_at IS NULL) = (voided_by IS NULL)
        AND (voided_at IS NULL) = (void_reason IS NULL)),
    UNIQUE (org_id, id),
    FOREIGN KEY (org_id, vendor_id) REFERENCES vendors(org_id, id),
    FOREIGN KEY (org_id, document_id) REFERENCES documents(org_id, id)
);
CREATE UNIQUE INDEX vendor_credit_live_number ON vendor_credits(org_id, vendor_id, credit_key)
    WHERE voided_at IS NULL;
ALTER TABLE vendor_credits ENABLE ROW LEVEL SECURITY;
ALTER TABLE vendor_credits FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON vendor_credits
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

CREATE TABLE vendor_credit_applications (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    credit_id uuid NOT NULL,
    bill_id uuid NOT NULL,
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    applied_by text NOT NULL,
    applied_at timestamptz NOT NULL,
    removed_at timestamptz,
    removed_by text,
    CHECK ((removed_at IS NULL) = (removed_by IS NULL)),
    FOREIGN KEY (org_id, credit_id) REFERENCES vendor_credits(org_id, id),
    FOREIGN KEY (org_id, bill_id) REFERENCES bills(org_id, id)
);
CREATE INDEX vendor_credit_live_bill ON vendor_credit_applications(org_id, bill_id) WHERE removed_at IS NULL;
CREATE INDEX vendor_credit_live_application ON vendor_credit_applications(org_id, credit_id) WHERE removed_at IS NULL;
ALTER TABLE vendor_credit_applications ENABLE ROW LEVEL SECURITY;
ALTER TABLE vendor_credit_applications FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON vendor_credit_applications
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
