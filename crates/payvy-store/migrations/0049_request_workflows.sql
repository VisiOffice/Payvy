-- Request workflows (docs/requests.md): company-defined intake forms with an
-- approval chain whose outcome is a new vendor, or a request about an
-- existing one. Adds the Vendor owner role, who sees only their own vendors
-- and requests.

-- A fifth role: vendor_owner.
ALTER TABLE actor_roles DROP CONSTRAINT actor_roles_roles_check;
ALTER TABLE actor_roles ADD CONSTRAINT actor_roles_roles_check CHECK (
    cardinality(roles) BETWEEN 1 AND 5
    AND roles <@ ARRAY['admin', 'ap_clerk', 'approver', 'payment_releaser', 'vendor_owner']::text[]
);

-- Who owns the relationship with a vendor. Existing vendors have none.
ALTER TABLE vendors ADD COLUMN owner_actor text;
CREATE INDEX vendors_by_owner ON vendors (org_id, owner_actor) WHERE owner_actor IS NOT NULL;

-- Workflow versions. A row is never edited except to move its status:
-- active -> superseded (a new version replaced it) or active -> archived.
-- Requests point at the exact row they started under.
CREATE TABLE request_workflows (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    family_id uuid NOT NULL,
    version integer NOT NULL CHECK (version >= 1),
    status text NOT NULL CHECK (status IN ('active', 'superseded', 'archived')),
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 120),
    description text NOT NULL DEFAULT '',
    outcome text NOT NULL CHECK (outcome IN ('new_vendor', 'existing_vendor')),
    definition jsonb NOT NULL CHECK (jsonb_typeof(definition) = 'object'),
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    UNIQUE (org_id, id),
    UNIQUE (org_id, family_id, version)
);
CREATE UNIQUE INDEX request_workflows_one_active
    ON request_workflows (org_id, family_id) WHERE status = 'active';

-- One request. Where it stands among its approval steps is never stored:
-- requests::evaluate derives it from the answers and the approvals on the
-- current revision.
CREATE TABLE requests (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    workflow_id uuid NOT NULL,
    outcome text NOT NULL CHECK (outcome IN ('new_vendor', 'existing_vendor')),
    lifecycle text NOT NULL CHECK (lifecycle IN ('draft', 'submitted', 'sent_back', 'completed', 'declined', 'withdrawn')),
    revision integer NOT NULL DEFAULT 1 CHECK (revision >= 1),
    requested_by text NOT NULL,
    owner_actor text NOT NULL,
    vendor_id uuid,
    core jsonb NOT NULL CHECK (jsonb_typeof(core) = 'object'),
    answers jsonb NOT NULL CHECK (jsonb_typeof(answers) = 'object'),
    sent_back_note text,
    sent_back_by text,
    decline_reason text,
    decided_by text,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    submitted_at timestamptz,
    closed_at timestamptz,
    UNIQUE (org_id, id),
    FOREIGN KEY (org_id, workflow_id) REFERENCES request_workflows (org_id, id),
    FOREIGN KEY (org_id, vendor_id) REFERENCES vendors (org_id, id),
    CHECK ((lifecycle IN ('completed', 'declined', 'withdrawn')) = (closed_at IS NOT NULL)),
    CHECK (lifecycle <> 'sent_back' OR (sent_back_note IS NOT NULL AND sent_back_by IS NOT NULL)),
    CHECK (lifecycle <> 'declined' OR (decline_reason IS NOT NULL AND decided_by IS NOT NULL)),
    CHECK (lifecycle <> 'completed' OR (vendor_id IS NOT NULL AND decided_by IS NOT NULL)),
    CHECK (outcome <> 'existing_vendor' OR lifecycle = 'draft' OR vendor_id IS NOT NULL)
);
CREATE INDEX requests_by_requester ON requests (org_id, requested_by, updated_at DESC);
CREATE INDEX requests_by_owner ON requests (org_id, owner_actor, updated_at DESC);
CREATE INDEX requests_open ON requests (org_id, updated_at DESC)
    WHERE lifecycle IN ('submitted', 'sent_back');
CREATE INDEX requests_by_vendor ON requests (org_id, vendor_id) WHERE vendor_id IS NOT NULL;

-- Approvals are never edited or removed. A resubmitted request starts a new
-- revision, and only the current revision's approvals count; earlier ones
-- stay on the record.
CREATE TABLE request_approvals (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    request_id uuid NOT NULL,
    revision integer NOT NULL CHECK (revision >= 1),
    step_id text NOT NULL,
    actor text NOT NULL,
    note text,
    approved_at timestamptz NOT NULL,
    FOREIGN KEY (org_id, request_id) REFERENCES requests (org_id, id),
    UNIQUE (org_id, request_id, revision, step_id, actor)
);
CREATE INDEX request_approvals_by_actor ON request_approvals (org_id, actor);

-- Files attached to a request (W-9, order form, SOW, contract, COI), and
-- filed with the vendor once it exists. The bytes live in object storage
-- under storage_key, keyed by content hash like bill documents.
CREATE TABLE vendor_documents (
    id uuid PRIMARY KEY,
    org_id uuid NOT NULL REFERENCES organizations(id),
    request_id uuid,
    vendor_id uuid,
    field_id text,
    kind text NOT NULL CHECK (kind IN ('w9', 'w8', 'order_form', 'sow', 'contract', 'coi', 'other')),
    filename text NOT NULL CHECK (length(filename) BETWEEN 1 AND 255),
    content_type text NOT NULL,
    size_bytes bigint NOT NULL CHECK (size_bytes > 0),
    sha256 text NOT NULL,
    storage_key text NOT NULL,
    uploaded_by text NOT NULL,
    uploaded_at timestamptz NOT NULL,
    FOREIGN KEY (org_id, request_id) REFERENCES requests (org_id, id),
    FOREIGN KEY (org_id, vendor_id) REFERENCES vendors (org_id, id),
    CHECK (request_id IS NOT NULL OR vendor_id IS NOT NULL)
);
CREATE INDEX vendor_documents_by_request ON vendor_documents (org_id, request_id) WHERE request_id IS NOT NULL;
CREATE INDEX vendor_documents_by_vendor ON vendor_documents (org_id, vendor_id) WHERE vendor_id IS NOT NULL;

DO $$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['request_workflows', 'requests', 'request_approvals', 'vendor_documents'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY org_isolation ON %I '
            'USING (org_id = NULLIF(current_setting(''payvy.org_id'', true), '''')::uuid) '
            'WITH CHECK (org_id = NULLIF(current_setting(''payvy.org_id'', true), '''')::uuid)',
            t
        );
    END LOOP;
END $$;
