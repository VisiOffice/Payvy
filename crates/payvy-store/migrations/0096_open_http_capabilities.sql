-- Store server-advertised capabilities from GET /v1/capabilities on open_http
-- ledger connections so Settings and posting respect optional features without
-- an extra HTTP round-trip on every call.
ALTER TABLE ledger_connections ADD COLUMN remote_capabilities jsonb;
