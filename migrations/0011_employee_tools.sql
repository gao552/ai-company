CREATE TABLE employee_credentials (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    employment_id uuid NOT NULL REFERENCES employments(id) ON DELETE CASCADE,
    secret_hash text NOT NULL,
    expires_at timestamptz NOT NULL,
    revoked_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE UNIQUE INDEX active_employee_bearer_digest
    ON employee_credentials(secret_hash)
    WHERE revoked_at IS NULL;

CREATE INDEX employee_credentials_employment_idx
    ON employee_credentials(employment_id)
    WHERE revoked_at IS NULL;

CREATE TABLE hiring_requests (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    requester_employment_id uuid NOT NULL REFERENCES employments(id),
    related_task_id uuid REFERENCES tasks(id),
    role_title text NOT NULL CHECK (btrim(role_title) <> ''),
    skills_required text NOT NULL CHECK (btrim(skills_required) <> ''),
    reason text NOT NULL CHECK (btrim(reason) <> ''),
    status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'dismissed', 'fulfilled')),
    version integer NOT NULL DEFAULT 1 CHECK (version > 0),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE INDEX hiring_requests_status_idx ON hiring_requests(status, created_at DESC);
