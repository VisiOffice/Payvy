CREATE TABLE sites (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL REFERENCES vendors(id),
    name text NOT NULL,
    service_address text NOT NULL,
    street_key text NOT NULL,
    vendor_reference text,
    reference_key text,
    expectation jsonb,
    ledger_connection_id uuid REFERENCES ledger_connections(id),
    ledger_segment_ids text[] NOT NULL DEFAULT '{}',
    retired_at timestamptz,
    retired_by text,
    retirement_reason text,
    UNIQUE (org_id, vendor_id, id)
);
CREATE UNIQUE INDEX sites_live_names ON sites(org_id,vendor_id,lower(name)) WHERE retired_at IS NULL;
CREATE UNIQUE INDEX sites_live_addresses ON sites(org_id,vendor_id,street_key) WHERE retired_at IS NULL;
ALTER TABLE sites ENABLE ROW LEVEL SECURITY;
ALTER TABLE sites FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON sites USING (org_id = NULLIF(current_setting('payvy.org_id',true),'')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id',true),'')::uuid);

ALTER TABLE purchase_orders ADD COLUMN site_id uuid,
    ADD COLUMN site_assigned_manually boolean NOT NULL DEFAULT false,
    ADD FOREIGN KEY (org_id,vendor_id,site_id) REFERENCES sites(org_id,vendor_id,id);
CREATE INDEX purchase_orders_site ON purchase_orders(site_id) WHERE site_id IS NOT NULL;

CREATE TABLE vendor_card_sites (
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_card_id uuid NOT NULL REFERENCES vendor_cards(id),
    site_id uuid NOT NULL REFERENCES sites(id),
    PRIMARY KEY (vendor_card_id,site_id),
    UNIQUE (org_id,site_id)
);
ALTER TABLE vendor_card_sites ENABLE ROW LEVEL SECURITY;
ALTER TABLE vendor_card_sites FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON vendor_card_sites USING (org_id = NULLIF(current_setting('payvy.org_id',true),'')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id',true),'')::uuid);

ALTER TABLE vendor_po_policies
    ADD COLUMN site_expectation text NOT NULL DEFAULT 'flag_only' CHECK(site_expectation IN ('flag_only','enforce')),
    ADD COLUMN site_grace_days integer NOT NULL DEFAULT 10 CHECK(site_grace_days >= 0),
    ADD COLUMN site_tolerance_cents bigint NOT NULL DEFAULT 0 CHECK(site_tolerance_cents >= 0);
