-- Entering a vendor's bank details for Airwallex (#212). Creating a
-- beneficiary needs Beneficiaries Write on the key, which can't be probed
-- without creating one, so like transfers it is 'unknown' until Airwallex
-- first answers a beneficiary call, then 'allowed' or 'refused'. A refused
-- key is asked to be replaced before Payvy sends details again; replacing
-- the key sets it back to 'unknown'. Nothing here is secret.

ALTER TABLE airwallex_connections ADD COLUMN beneficiaries_write text NOT NULL DEFAULT 'unknown'
    CHECK (beneficiaries_write IN ('unknown', 'allowed', 'refused'));
