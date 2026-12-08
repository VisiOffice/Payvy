-- The vendor portal's groundwork: who at a vendor may sign in, the emailed
-- links that let them, and their sessions.
--
-- A vendor contact is added only by a person at the company. It is never
-- taken from `vendors.email`, which agents and extraction can write: the
-- same reasoning that keeps `remittance_email` person-set (0045).
--
-- Links and sessions store only SHA-256 hashes. Like `email_proofs` and
-- `sessions`, `portal_links`, `portal_sessions` and `portal_contact_routes`
-- are read before any organization is known, so they have no row-level
-- security; they hold opaque ids and hashes only (no address, no name).
-- Every read of a vendor's data goes through `payvy_store::portal::scope`,
-- which takes (org, vendor) and re-checks the contact.

CREATE TABLE portal_settings (
    org_id uuid PRIMARY KEY REFERENCES organizations(id),
    enabled boolean NOT NULL DEFAULT false,
    -- The name portal emails come from; NULL uses the company's name.
    sender_name text CHECK (sender_name IS NULL OR length(sender_name) BETWEEN 1 AND 80),
    updated_at timestamptz NOT NULL,
    updated_by text NOT NULL
);
ALTER TABLE portal_settings ENABLE ROW LEVEL SECURITY;
ALTER TABLE portal_settings FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON portal_settings
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);

CREATE TABLE vendor_contacts (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL REFERENCES vendors(id),
    -- Stored lowercase.
    email text NOT NULL CHECK (email = lower(email) AND email LIKE '%_@_%' AND length(email) <= 320),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    portal_access boolean NOT NULL DEFAULT true,
    added_by text NOT NULL,
    added_at timestamptz NOT NULL,
    removed_by text,
    removed_at timestamptz,
    CHECK ((removed_at IS NULL) = (removed_by IS NULL))
);
-- One live contact per address per vendor.
CREATE UNIQUE INDEX vendor_contacts_live ON vendor_contacts (org_id, vendor_id, email)
    WHERE removed_at IS NULL;
CREATE INDEX vendor_contacts_vendor ON vendor_contacts (org_id, vendor_id, added_at);
ALTER TABLE vendor_contacts ENABLE ROW LEVEL SECURITY;
ALTER TABLE vendor_contacts FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON vendor_contacts
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);

-- Which companies' live contacts an address is, for asking for a sign-in
-- link before any company is known. Only the SHA-256 of the lowercase
-- address. A row exists exactly while its contact is live with portal
-- access; it is written and removed in the contact command's transaction.
CREATE TABLE portal_contact_routes (
    contact_id uuid PRIMARY KEY,
    email_hash text NOT NULL,
    org_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE
);
CREATE INDEX portal_contact_routes_email ON portal_contact_routes (email_hash);

CREATE TABLE portal_links (
    token_hash text PRIMARY KEY,
    -- 'invite': `vendor.portal_invite`, 7 days. 'sign_in': asked for on the
    -- portal's front page, 30 minutes. Either opens once.
    kind text NOT NULL CHECK (kind IN ('invite', 'sign_in')),
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL,
    contact_id uuid NOT NULL,
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    used_at timestamptz,
    -- The contact was removed or lost access, or a newer invitation
    -- replaced this one.
    revoked_at timestamptz
);
CREATE INDEX portal_links_contact ON portal_links (contact_id, created_at);

CREATE TABLE portal_sessions (
    token_hash text PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL,
    contact_id uuid NOT NULL,
    created_at timestamptz NOT NULL,
    -- 12 hours after it started.
    expires_at timestamptz NOT NULL,
    -- Idle for an hour ends it.
    last_seen_at timestamptz NOT NULL,
    ended_at timestamptz
);
CREATE INDEX portal_sessions_contact ON portal_sessions (contact_id, created_at);
