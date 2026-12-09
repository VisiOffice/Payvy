-- Read-only API keys for vendors (issue #189).
--
-- A signed-in vendor contact creates a key for its own (company, vendor).
-- The key runs only the read-only `portal.*` commands a contact can, over
-- REST and MCP. Only the SHA-256 hash is stored; the secret is shown once
-- at creation. The key carries its company id in plain text
-- (`pvk_<org>_<secret>`) so it can be looked up inside that company's
-- row-level-security scope without a pre-auth route table.
--
-- Removing the contact, stopping its portal access, or turning the portal
-- off revokes its keys in the same transaction.

CREATE TABLE vendor_api_keys (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL REFERENCES vendors(id),
    -- The contact that created the key. Removing it revokes the key.
    contact_id uuid NOT NULL REFERENCES vendor_contacts(id),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
    key_hash text NOT NULL UNIQUE,
    created_at timestamptz NOT NULL,
    created_by text NOT NULL,
    -- Every key expires: at most a year out, set by the command.
    expires_at timestamptz NOT NULL,
    last_used_at timestamptz,
    -- When each command's use by this key was last written to the events,
    -- so reads are on the record once an hour per command, not once each.
    use_recorded jsonb NOT NULL DEFAULT '{}',
    revoked_at timestamptz,
    revoked_by text,
    CHECK (expires_at > created_at),
    CHECK ((revoked_at IS NULL) = (revoked_by IS NULL))
);
CREATE INDEX vendor_api_keys_vendor ON vendor_api_keys (org_id, vendor_id, created_at);
CREATE INDEX vendor_api_keys_contact ON vendor_api_keys (org_id, contact_id, created_at);
ALTER TABLE vendor_api_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE vendor_api_keys FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON vendor_api_keys
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);
