-- Payment details a vendor contact gives in the vendor portal (issue #184).
--
-- A vendor's mailbox can be taken over, so nothing a vendor types changes
-- where it is paid. A submission only starts a payee proposal, which a
-- person at the company accepts under the two-person payee rule. Which way
-- the details go follows how the company pays:
--
-- - `bank_invite` (Mercury): Mercury emails the contact its own page for
--   the details, which never reach Payvy. `invite_id` is the invitation;
--   the invitation checker proposes the payee as for any invitation, with
--   `originated_by` the vendor contact. What the vendor sees is derived from
--   the invitation and the proposal, never stored twice.
-- - `held` (Airwallex): the values of Airwallex's beneficiary form are
--   sealed under PAYVY_SECRETS_KEY (bound to the org and this row) and held
--   for a person. Accepting creates the beneficiary (#213); declining,
--   a newer submission, or 30 days delete the sealed values, leaving the
--   last four and the fingerprint.
--
-- No full account or routing number is ever stored in the clear here:
-- `destination` is a display with the last four only, and `fingerprint` is
-- the destination fingerprint `vendor_payees.destination_fingerprint` uses.

CREATE TABLE portal_payment_details (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL REFERENCES vendors(id),
    contact_id uuid NOT NULL REFERENCES vendor_contacts(id),
    connection_id uuid NOT NULL REFERENCES bank_connections(id),
    route text NOT NULL CHECK (route IN ('bank_invite', 'held')),
    method text NOT NULL CHECK (method IN ('ach', 'check', 'domestic_wire', 'real_time_payment', 'fednow')),
    -- bank_invite: the invitation; held: never.
    invite_id uuid REFERENCES vendor_payee_invites(id),
    -- held: the scenario and what a person checks (`USD ACH ••4321`).
    entity_type text CHECK (entity_type IS NULL OR entity_type IN ('company', 'personal')),
    destination text,
    last_four text CHECK (last_four IS NULL OR last_four ~ '^[0-9A-Za-z]{1,4}$'),
    fingerprint text,
    details_sealed bytea,
    -- held: open until a person (or Payvy, after 30 days) closes it.
    outcome text CHECK (outcome IS NULL OR outcome IN ('accepted', 'declined', 'replaced', 'expired')),
    -- held, accepted: the payee it became (#213).
    payee_id uuid REFERENCES vendor_payees(id),
    expires_at timestamptz,
    created_at timestamptz NOT NULL,
    created_by text NOT NULL,
    closed_at timestamptz,
    closed_by text,
    CHECK ((outcome IS NULL) = (closed_at IS NULL) AND (closed_at IS NULL) = (closed_by IS NULL)),
    CHECK (route <> 'bank_invite' OR (invite_id IS NOT NULL AND details_sealed IS NULL
        AND outcome IS NULL AND fingerprint IS NULL AND expires_at IS NULL)),
    CHECK (route <> 'held' OR (invite_id IS NULL AND destination IS NOT NULL
        AND fingerprint IS NOT NULL AND expires_at IS NOT NULL AND entity_type IS NOT NULL)),
    -- Sealed values live only while a held submission is open.
    CHECK (details_sealed IS NULL OR (route = 'held' AND outcome IS NULL))
);
CREATE INDEX portal_payment_details_vendor ON portal_payment_details (org_id, vendor_id, created_at);
-- At most one open held submission per vendor: a newer one replaces it.
CREATE UNIQUE INDEX portal_payment_details_one_held ON portal_payment_details (org_id, vendor_id)
    WHERE route = 'held' AND outcome IS NULL;
ALTER TABLE portal_payment_details ENABLE ROW LEVEL SECURITY;
ALTER TABLE portal_payment_details FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON portal_payment_details
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);
