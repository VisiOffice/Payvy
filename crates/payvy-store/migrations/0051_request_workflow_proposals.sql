-- Agent-proposed request workflows (docs/requests.md): a full workflow
-- definition drafted by an agent (or a person) that only an Admin can
-- make live. Proposals live apart from request_workflows so declining
-- one never burns a version number.

CREATE TABLE request_workflow_proposals (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    family_id uuid,
    -- The family's latest version when this was proposed. Accepting is
    -- refused once the workflow has changed since.
    base_workflow_id uuid,
    status text NOT NULL CHECK (status IN ('proposed', 'accepted', 'declined')),
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 120),
    description text NOT NULL DEFAULT '',
    outcome text NOT NULL CHECK (outcome IN ('new_vendor', 'existing_vendor')),
    definition jsonb NOT NULL CHECK (jsonb_typeof(definition) = 'object'),
    reason text,
    proposed_by text NOT NULL,
    proposed_at timestamptz NOT NULL,
    decided_by text,
    decided_at timestamptz,
    decline_reason text,
    created_workflow_id uuid,
    FOREIGN KEY (org_id, created_workflow_id) REFERENCES request_workflows (org_id, id),
    CHECK ((status IN ('accepted', 'declined')) = (decided_by IS NOT NULL AND decided_at IS NOT NULL)),
    CHECK ((status = 'accepted') = (created_workflow_id IS NOT NULL))
);
CREATE INDEX request_workflow_proposals_open
    ON request_workflow_proposals (org_id, proposed_at DESC) WHERE status = 'proposed';
ALTER TABLE request_workflow_proposals ENABLE ROW LEVEL SECURITY;
ALTER TABLE request_workflow_proposals FORCE ROW LEVEL SECURITY;
CREATE POLICY org_isolation ON request_workflow_proposals
    USING (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid)
    WITH CHECK (org_id = NULLIF(current_setting('payvy.org_id', true), '')::uuid);
