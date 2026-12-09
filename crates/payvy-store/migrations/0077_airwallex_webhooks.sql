-- Airwallex signed webhooks for transfer updates (#211). The endpoint
-- secret a person pastes from Airwallex (Developer > Webhooks) is sealed
-- under PAYVY_SECRETS_KEY, bound to (org, connection) like the API key;
-- it never appears in a result, event, error or log. Only when the last
-- verified event arrived is shown, so a broken setup can be seen.

ALTER TABLE airwallex_connections ADD COLUMN webhook_secret_sealed bytea;
ALTER TABLE airwallex_connections ADD COLUMN webhook_last_event_at timestamptz;

-- Each verified event id is stored once, so repeated and out-of-order
-- deliveries are harmless. A webhook only triggers a fresh read of the
-- transfer from Airwallex; nothing in its body changes a payment.
CREATE TABLE airwallex_webhook_events (
    connection_id uuid NOT NULL REFERENCES bank_connections(id),
    org_id uuid NOT NULL REFERENCES organizations(id),
    event_id text NOT NULL,
    name text NOT NULL,
    received_at timestamptz NOT NULL,
    PRIMARY KEY (connection_id, event_id)
);
ALTER TABLE airwallex_webhook_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE airwallex_webhook_events FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON airwallex_webhook_events
    USING (org_id = current_setting('payvy.org_id', true)::uuid)
    WITH CHECK (org_id = current_setting('payvy.org_id', true)::uuid);

-- Narrow pre-auth routing lookup: the webhook route names only the
-- connection, so this maps it to its company. It holds no secrets and
-- deliberately has no RLS policy (like the SSO routing tables); every
-- read after it runs in an org-scoped transaction.
CREATE TABLE airwallex_webhook_routes (
    connection_id uuid PRIMARY KEY REFERENCES bank_connections(id),
    org_id uuid NOT NULL REFERENCES organizations(id)
);
-- Rows arrive with new connections, and again when a person sets the
-- webhook secret, so connections from before this migration are routed
-- as soon as their secret is set (a webhook can't verify before that).
-- A connection never changes company, so an existing route is never
-- rewritten (inserts are ON CONFLICT DO NOTHING).
