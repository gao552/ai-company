CREATE TABLE approval_policies (
    id uuid PRIMARY KEY,
    action text NOT NULL UNIQUE CHECK (btrim(action) <> ''),
    name text NOT NULL CHECK (btrim(name) <> ''),
    required boolean NOT NULL,
    steps text[] NOT NULL CHECK (cardinality(steps) > 0),
    version integer NOT NULL DEFAULT 1 CHECK (version > 0),
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE approval_requests (
    id uuid PRIMARY KEY,
    applicant_id uuid NOT NULL REFERENCES human_principals(id),
    policy_id uuid NOT NULL REFERENCES approval_policies(id),
    policy_snapshot jsonb NOT NULL,
    action text NOT NULL,
    payload jsonb NOT NULL,
    title text NOT NULL CHECK (btrim(title) <> ''),
    reason text NOT NULL,
    status text NOT NULL DEFAULT 'pending' CHECK (status IN
        ('pending','approved','rejected','withdrawn','cancelled','executing','executed','failed')),
    step integer NOT NULL DEFAULT 1,
    total integer NOT NULL CHECK (total > 0),
    CHECK (step BETWEEN 1 AND total),
    version integer NOT NULL DEFAULT 1 CHECK (version > 0),
    result jsonb,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX approval_requests_queue ON approval_requests(status, created_at DESC, id);

CREATE TABLE approval_steps (
    approval_id uuid NOT NULL REFERENCES approval_requests(id),
    ordinal integer NOT NULL CHECK (ordinal > 0),
    name text NOT NULL,
    reviewer_id uuid NOT NULL REFERENCES human_principals(id),
    decision text CHECK (decision IN ('approve','reject')),
    comment text,
    decided_at timestamptz,
    PRIMARY KEY(approval_id,ordinal),
    CHECK ((decision IS NULL) = (decided_at IS NULL))
);

CREATE TABLE approval_events (
    approval_id uuid NOT NULL REFERENCES approval_requests(id),
    version integer NOT NULL,
    actor_id uuid NOT NULL REFERENCES human_principals(id),
    event text NOT NULL,
    comment text NOT NULL,
    request_id uuid NOT NULL,
    occurred_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (approval_id,version)
);

CREATE TRIGGER approval_events_append_only
    BEFORE UPDATE OR DELETE OR TRUNCATE ON approval_events
    FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();

CREATE TRIGGER approval_requests_immutable_content
    BEFORE UPDATE OF id, applicant_id, policy_id, policy_snapshot, action, payload, title, reason, total, created_at
    ON approval_requests FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_mutation();
