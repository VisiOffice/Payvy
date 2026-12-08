ALTER TABLE ledger_links DROP CONSTRAINT ledger_links_entity_check;
ALTER TABLE ledger_links ADD CONSTRAINT ledger_links_entity_check
    CHECK (entity IN ('vendor', 'bill', 'payment', 'credit_adjustment'));

ALTER TABLE ledger_jobs DROP CONSTRAINT ledger_jobs_kind_check;
ALTER TABLE ledger_jobs ADD CONSTRAINT ledger_jobs_kind_check
    CHECK (kind IN ('post_bill', 'post_payment', 'bank_reference', 'post_credit_adjustment', 'reverse_credit_adjustment'));

-- A bill replay while its adjustment is backing off must leave a single
-- claimable job. A dead job can still be retried by posting the bill again.
CREATE UNIQUE INDEX ledger_jobs_one_credit_adjustment ON ledger_jobs (org_id, bill_id)
    WHERE kind = 'post_credit_adjustment' AND status IN ('pending', 'sending', 'failed');
