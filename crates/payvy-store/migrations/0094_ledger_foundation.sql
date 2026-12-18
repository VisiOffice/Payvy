-- Multi-provider ledger foundation (#273):
-- 1. Allow 'open_http' alongside existing providers.
-- 2. Store the company/entity display name reported by the ledger.
-- 3. Enforce at most one live connection (active or needs_auth) per org so a
--    connection awaiting re-auth stays visible in Settings instead of vanishing.
-- 4. Allow pausing ledger jobs on needs_auth without burning their retry cap.

ALTER TABLE ledger_connections DROP CONSTRAINT ledger_connections_provider_check;
ALTER TABLE ledger_connections ADD CONSTRAINT ledger_connections_provider_check
    CHECK (provider IN ('netsuite', 'visibooks', 'open_http', 'qbo', 'xero'));

ALTER TABLE ledger_connections ADD COLUMN entity_name text;

DROP INDEX ledger_connections_one_active;
CREATE UNIQUE INDEX ledger_connections_one_active
    ON ledger_connections (org_id) WHERE status IN ('active', 'needs_auth');

ALTER TABLE ledger_jobs DROP CONSTRAINT ledger_jobs_status_check;
ALTER TABLE ledger_jobs ADD CONSTRAINT ledger_jobs_status_check
    CHECK (status IN ('pending', 'sending', 'done', 'failed', 'dead', 'paused'));

ALTER TABLE ledger_jobs ADD COLUMN paused_reason text;

DROP INDEX ledger_jobs_one_live;
CREATE UNIQUE INDEX ledger_jobs_one_live
    ON ledger_jobs (org_id, kind, bill_id, payment_id)
    NULLS NOT DISTINCT WHERE status IN ('pending', 'sending', 'paused');

DROP INDEX ledger_jobs_one_credit_adjustment;
CREATE UNIQUE INDEX ledger_jobs_one_credit_adjustment
    ON ledger_jobs (org_id, bill_id)
    WHERE kind = 'post_credit_adjustment' AND status IN ('pending', 'sending', 'failed', 'paused');
