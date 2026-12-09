-- Messages with a vendor on a bill, and the note a dispute shows the vendor
-- (issue #186).
--
-- A message is text a person wrote for the vendor, or text the vendor wrote
-- back. It is the only company prose a vendor sees. What a person writes on
-- bill.reject, bill.void, or a dispute's reason stays internal and is never
-- copied into a message or into vendor_note.
--
-- A draft is one row per bill and is company-only: portal queries never
-- select it. Sending deletes the draft. A notice is the durable outbox row
-- for the email that says a message is waiting in the portal. The notice
-- does not store the message body; delivery reads the bill and the contact,
-- never the words.

CREATE TABLE bill_messages (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    bill_id uuid NOT NULL,
    direction text NOT NULL CHECK (direction IN ('to_vendor', 'from_vendor')),
    body text NOT NULL CHECK (char_length(btrim(body)) BETWEEN 1 AND 4000),
    author_actor text NOT NULL,
    created_at timestamptz NOT NULL,
    -- The order messages were written in. Two messages can share a
    -- timestamp, and which came last decides whether a question is open.
    seq bigint GENERATED ALWAYS AS IDENTITY,
    FOREIGN KEY (org_id, bill_id) REFERENCES bills (org_id, id)
);
CREATE INDEX bill_messages_bill ON bill_messages (org_id, bill_id, seq DESC);

-- One unsent draft per bill. The portal has no query against this table.
CREATE TABLE bill_message_drafts (
    bill_id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    body text NOT NULL CHECK (char_length(btrim(body)) BETWEEN 1 AND 4000),
    author_actor text NOT NULL,
    updated_at timestamptz NOT NULL,
    FOREIGN KEY (org_id, bill_id) REFERENCES bills (org_id, id)
);

CREATE TABLE bill_message_documents (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    message_id uuid NOT NULL REFERENCES bill_messages(id),
    document_id uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('file', 'credit_memo', 'corrected_invoice')),
    UNIQUE (message_id, document_id),
    FOREIGN KEY (org_id, document_id) REFERENCES documents (org_id, id)
);
-- A reply carries at most one corrected invoice. The command checks too;
-- this holds if a caller forgets.
CREATE UNIQUE INDEX bill_message_one_corrected
    ON bill_message_documents (message_id)
    WHERE kind = 'corrected_invoice';

CREATE TABLE bill_message_notices (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    message_id uuid NOT NULL REFERENCES bill_messages(id),
    contact_id uuid NOT NULL REFERENCES vendor_contacts(id),
    status text NOT NULL CHECK (status IN (
        'queued', 'sending', 'sent', 'logged', 'failed', 'cancelled', 'unknown'
    )),
    attempts integer NOT NULL DEFAULT 0,
    reason text,
    next_attempt_at timestamptz NOT NULL,
    attempted_at timestamptz,
    finished_at timestamptz,
    created_at timestamptz NOT NULL,
    UNIQUE (message_id, contact_id)
);
CREATE INDEX bill_message_notices_pending ON bill_message_notices (org_id, next_attempt_at, id)
    WHERE status IN ('queued', 'sending');

ALTER TABLE bill_messages ENABLE ROW LEVEL SECURITY;
ALTER TABLE bill_messages FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON bill_messages
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);

ALTER TABLE bill_message_drafts ENABLE ROW LEVEL SECURITY;
ALTER TABLE bill_message_drafts FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON bill_message_drafts
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);

ALTER TABLE bill_message_documents ENABLE ROW LEVEL SECURITY;
ALTER TABLE bill_message_documents FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON bill_message_documents
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);

ALTER TABLE bill_message_notices ENABLE ROW LEVEL SECURITY;
ALTER TABLE bill_message_notices FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON bill_message_notices
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);

-- Shown to the vendor with the amount withheld. `reason` is internal and
-- is not copied into this column, including for disputes opened before.
ALTER TABLE bill_disputes ADD COLUMN vendor_note text
    CHECK (vendor_note IS NULL OR char_length(btrim(vendor_note)) BETWEEN 1 AND 4000);
