-- Record who a payee proposal originated from when it differs from proposed_by
-- (for example, an invitation sent by a person and completed by the bank worker).
ALTER TABLE vendor_payees ADD COLUMN originated_by text;

-- Forced RLS applies to migrations too (see 0027): lift it briefly so
-- already-open invitation proposals across all organizations are backfilled
-- with the inviter as their origin.
ALTER TABLE vendor_payees NO FORCE ROW LEVEL SECURITY;
ALTER TABLE vendor_payee_invites NO FORCE ROW LEVEL SECURITY;
UPDATE vendor_payees vp
SET originated_by = i.created_by
FROM vendor_payee_invites i
WHERE i.proposal_id = vp.id
  AND i.org_id = vp.org_id
  AND vp.originated_by IS NULL;
ALTER TABLE vendor_payee_invites FORCE ROW LEVEL SECURITY;
ALTER TABLE vendor_payees FORCE ROW LEVEL SECURITY;
