ALTER TABLE vendor_cards ADD COLUMN funding text NOT NULL DEFAULT 'open'
    CHECK (funding IN ('open','per_bill'));
CREATE UNIQUE INDEX vendor_cards_org_id ON vendor_cards(org_id,id);
CREATE UNIQUE INDEX bank_connections_org_id ON bank_connections(org_id,id);
CREATE TABLE card_issue_attempts (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL,
    connection_id uuid NOT NULL,
    requested_scope jsonb NOT NULL,
    state text NOT NULL CHECK (state IN ('unknown','applied','failed')),
    vendor_card_id uuid,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    FOREIGN KEY (org_id,vendor_card_id) REFERENCES vendor_cards(org_id,id),
    FOREIGN KEY (org_id,vendor_id) REFERENCES vendors(org_id,id),
    FOREIGN KEY (org_id,connection_id) REFERENCES bank_connections(org_id,id),
    CHECK ((state = 'applied') = (vendor_card_id IS NOT NULL))
);
CREATE UNIQUE INDEX card_issue_pending ON card_issue_attempts(org_id,vendor_id,connection_id)
    WHERE state = 'unknown';
ALTER TABLE card_issue_attempts ENABLE ROW LEVEL SECURITY;
ALTER TABLE card_issue_attempts FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON card_issue_attempts
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

CREATE TABLE card_fundings (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_card_id uuid NOT NULL,
    bill_id uuid,
    old_target bigint NOT NULL CHECK (old_target >= 0),
    new_target bigint NOT NULL CHECK (new_target >= 0),
    old_interval text NOT NULL CHECK (old_interval IN ('daily','weekly','monthly','yearly')),
    state text NOT NULL CHECK (state IN ('unknown','applied','failed')),
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    FOREIGN KEY (org_id,bill_id) REFERENCES bills(org_id,id),
    FOREIGN KEY (org_id,vendor_card_id) REFERENCES vendor_cards(org_id,id)
);
CREATE INDEX card_fundings_card ON card_fundings(org_id,vendor_card_id,created_at);
CREATE INDEX card_fundings_bill ON card_fundings(org_id,bill_id) WHERE bill_id IS NOT NULL;
ALTER TABLE card_fundings ENABLE ROW LEVEL SECURITY;
ALTER TABLE card_fundings FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON card_fundings
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
