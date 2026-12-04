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
    seq bigint GENERATED ALWAYS AS IDENTITY,
    purpose text NOT NULL CHECK(purpose IN ('release','auto_release','mode_change','reconcile','issue')),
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

-- The card a particular release authorized, including releases on bank-managed cards.
ALTER TABLE bills NO FORCE ROW LEVEL SECURITY;
ALTER TABLE vendor_cards NO FORCE ROW LEVEL SECURITY;
ALTER TABLE bills ADD COLUMN released_vendor_card_id uuid,
    ADD FOREIGN KEY (org_id,released_vendor_card_id) REFERENCES vendor_cards(org_id,id);
ALTER TABLE bills FORCE ROW LEVEL SECURITY;
ALTER TABLE vendor_cards FORCE ROW LEVEL SECURITY;
CREATE INDEX bills_released_card ON bills(org_id,released_vendor_card_id)
    WHERE state = 'open' AND released_vendor_card_id IS NOT NULL;
ALTER TABLE organizations ADD COLUMN card_wait_days integer NOT NULL DEFAULT 14 CHECK(card_wait_days > 0);
