-- Outgoing webhooks (docs/webhooks.md): an address a company's Admin
-- registers to be nudged when events happen. A delivery lists event ids
-- and kinds only; the receiver reads the events from the event feed.
CREATE TABLE webhook_endpoints (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    url text NOT NULL CHECK (char_length(url) BETWEEN 1 AND 2000),
    kinds text[] NOT NULL DEFAULT '{}',
    secret_sealed bytea NOT NULL,
    previous_secret_sealed bytea,
    previous_secret_until timestamptz,
    status text NOT NULL CHECK (status IN ('active', 'paused', 'failing', 'deleted')),
    delivered_through_id bigint NOT NULL DEFAULT 0,
    consecutive_failures integer NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL,
    last_success_at timestamptz,
    last_failure_at timestamptz,
    last_status_code integer,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL
);
CREATE INDEX webhook_endpoints_due ON webhook_endpoints (org_id, next_attempt_at)
    WHERE status = 'active';

ALTER TABLE webhook_endpoints ENABLE ROW LEVEL SECURITY;
ALTER TABLE webhook_endpoints FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON webhook_endpoints
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);

CREATE TABLE webhook_deliveries (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    endpoint_id uuid NOT NULL REFERENCES webhook_endpoints(id),
    from_id bigint NOT NULL,
    to_id bigint NOT NULL,
    event_count integer NOT NULL,
    status text NOT NULL CHECK (status IN ('sending', 'delivered', 'failed')),
    -- HTTP status code or a fixed failure word: timeout, connect, tls,
    -- refused_address, status. Never a response body.
    failure text,
    status_code integer,
    attempt integer NOT NULL,
    started_at timestamptz NOT NULL,
    finished_at timestamptz
);
CREATE INDEX webhook_deliveries_endpoint ON webhook_deliveries (org_id, endpoint_id, started_at DESC);

ALTER TABLE webhook_deliveries ENABLE ROW LEVEL SECURITY;
ALTER TABLE webhook_deliveries FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON webhook_deliveries
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
