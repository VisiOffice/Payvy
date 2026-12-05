-- Workflow emails for requests (docs/requests.md, docs/notifications.md).
-- Kept apart from `notifications`, which belongs to bills, the way
-- remittances are. Open notices (approve, complete, sent_back) are
-- reconciled by the notification worker; terminal ones (completed,
-- declined) are queued only in the transaction that closes the request.
CREATE TABLE request_notifications (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    request_id uuid NOT NULL,
    revision integer NOT NULL CHECK (revision >= 1),
    step_id text NOT NULL DEFAULT '',
    kind text NOT NULL CHECK (kind IN ('approve', 'complete', 'sent_back', 'completed', 'declined')),
    person_id uuid NOT NULL REFERENCES people(id),
    actor text NOT NULL,
    email text NOT NULL,
    reminder integer NOT NULL CHECK (reminder BETWEEN 0 AND 3),
    status text NOT NULL CHECK (status IN ('queued', 'sending', 'sent', 'logged', 'failed', 'unknown', 'cancelled')),
    attempts integer NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL,
    next_attempt_at timestamptz NOT NULL,
    attempted_at timestamptz,
    finished_at timestamptz,
    reason text,
    FOREIGN KEY (org_id, request_id) REFERENCES requests (org_id, id),
    CHECK ((kind = 'approve') = (step_id <> '')),
    CHECK (kind = 'approve' OR reminder = 0),
    UNIQUE (org_id, request_id, revision, step_id, kind, person_id, reminder)
);

CREATE INDEX request_notifications_pending
    ON request_notifications (org_id, next_attempt_at, id)
    WHERE status IN ('queued', 'sending');

CREATE INDEX request_notifications_request
    ON request_notifications (org_id, request_id, created_at);

ALTER TABLE request_notifications ENABLE ROW LEVEL SECURITY;
ALTER TABLE request_notifications FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON request_notifications
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
