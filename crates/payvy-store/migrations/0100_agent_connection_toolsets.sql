-- Optional MCP toolset filter on OAuth agent connections.
-- NULL means all allowed tools are listed (existing default).
-- Non-null narrows `tools/list` to the named toolsets without changing permissions.

ALTER TABLE agent_connections
    ADD COLUMN toolsets text[]
    CHECK (toolsets IS NULL OR cardinality(toolsets) >= 1);
