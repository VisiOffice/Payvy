-- Bank details a vendor enters in the portal take effect without a person
-- (#234), and Airwallex beneficiaries are created from held portal details
-- (#213).
--
-- `require_payee_approval` (off by default, for existing companies too)
-- brings back the person-accepts flow. Off, the vendor contact's details
-- become its payee in the same transaction as the proposal, accepted by
-- the vendor contact, and the change email always goes out.

ALTER TABLE portal_settings
    ADD COLUMN require_payee_approval boolean NOT NULL DEFAULT false;

-- held: Payvy's one attempt to create the Airwallex beneficiary from the
-- held values. `sending` is committed, and the sealed values deleted,
-- before the request goes out, so a crash or an unclear answer never sends
-- them again. `unclear` stays open in Waiting on you; `refused` closes the
-- submission (outcome `refused`): Airwallex created nothing.
ALTER TABLE portal_payment_details
    ADD COLUMN create_attempt text
        CHECK (create_attempt IS NULL OR create_attempt IN ('sending', 'unclear', 'created', 'refused')),
    ADD CONSTRAINT portal_payment_details_create_attempt_held
        CHECK (create_attempt IS NULL OR route = 'held'),
    DROP CONSTRAINT portal_payment_details_outcome_check,
    ADD CONSTRAINT portal_payment_details_outcome_check
        CHECK (outcome IS NULL OR outcome IN ('accepted', 'declined', 'replaced', 'expired', 'refused'));

-- What the company is told when a vendor contact changed where the vendor
-- is paid with no person accepting it: Waiting on you, until a person has
-- seen it. Last four digits only.
CREATE TABLE payee_change_notices (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    vendor_id uuid NOT NULL REFERENCES vendors(id),
    payee_id uuid NOT NULL REFERENCES vendor_payees(id),
    changed_by text NOT NULL,
    previous_last_four text CHECK (previous_last_four IS NULL OR previous_last_four ~ '^[0-9]{4}$'),
    new_last_four text CHECK (new_last_four IS NULL OR new_last_four ~ '^[0-9]{4}$'),
    created_at timestamptz NOT NULL,
    seen_at timestamptz,
    seen_by text,
    CHECK ((seen_at IS NULL) = (seen_by IS NULL))
);
CREATE INDEX payee_change_notices_unseen ON payee_change_notices (org_id, created_at)
    WHERE seen_at IS NULL;
ALTER TABLE payee_change_notices ENABLE ROW LEVEL SECURITY;
ALTER TABLE payee_change_notices FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON payee_change_notices
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);
