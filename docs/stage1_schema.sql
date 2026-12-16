-- ============================================================================
-- AI Company Framework - Stage 1 reference schema
-- Target: PostgreSQL 16+
-- Companion documents:
--   ai_company_framework_v0.2.md
--   stage1_invariant_tests.md
--
-- Encoded decisions:
--   1. One owner manages one company per database.
--   2. Employee identities persist across changes of employment.
--   3. A partial unique index limits each Agent to one un-ended employment.
--   4. There is at most one root department.
--   5. At most one active root leader is enforced by a partial
--      unique index. Root existence and reporting connectivity remain
--      service invariants checked under the company row lock.
--   6. Department leaders must be employments of that department
--      (composite FK). The active-status check remains a service invariant.
--   7. A department tree cycle and a reporting cycle are not expressible as
--      plain foreign keys; the service serializes organization writes by
--      locking companies FOR UPDATE in the same transaction as the audit row.
--
-- Operational notes:
--   - Partial unique indexes are not DEFERRABLE. When replacing an active
--     root or an un-ended employment inside one transaction, release the old
--     row first (for example set the old manager or end the old employment),
--     then establish the new one.
--   - The application database role should have only INSERT/SELECT on
--     audit_records. The API does not expose update/delete for audit rows.
--   - Apply this script inside one transaction (BEGIN/COMMIT below).
-- ============================================================================

BEGIN;

-- ---------------------------------------------------------------------------
-- Human principals and local credentials
-- ---------------------------------------------------------------------------
CREATE TABLE human_principals (
    id              uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    display_name    text NOT NULL CHECK (btrim(display_name) <> ''),
    status          text NOT NULL DEFAULT 'active'
                    CHECK (status IN ('active', 'disabled')),
    version         integer NOT NULL DEFAULT 1 CHECK (version > 0),
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE human_credentials (
    id              uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    human_id        uuid NOT NULL REFERENCES human_principals(id) ON DELETE CASCADE,
    credential_type text NOT NULL
                    CHECK (credential_type IN ('password', 'bearer_token')),
    -- Encoded password hash or bearer-token digest. Never store plaintext.
    secret_hash     text NOT NULL CHECK (btrim(secret_hash) <> ''),
    created_at      timestamptz NOT NULL DEFAULT now(),
    revoked_at      timestamptz,
    CHECK (revoked_at IS NULL OR revoked_at >= created_at)
);

CREATE INDEX human_credentials_active_human_idx
    ON human_credentials (human_id)
    WHERE revoked_at IS NULL;

-- ---------------------------------------------------------------------------
-- Company, agents, departments, positions
-- ---------------------------------------------------------------------------
CREATE TABLE companies (
    id              uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    owner_id        uuid NOT NULL REFERENCES human_principals(id),
    name            text NOT NULL CHECK (btrim(name) <> ''),
    description     text NOT NULL DEFAULT '',
    status          text NOT NULL DEFAULT 'active'
                    CHECK (status IN ('active', 'archived')),
    version         integer NOT NULL DEFAULT 1 CHECK (version > 0),
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX companies_singleton_uq ON companies ((true));

-- Employee profiles persist after an employment ends.
CREATE TABLE agents (
    id              uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    name            text NOT NULL CHECK (btrim(name) <> ''),
    biography       text NOT NULL DEFAULT '',
    personality     text NOT NULL DEFAULT '',
    version         integer NOT NULL DEFAULT 1 CHECK (version > 0),
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE departments (
    id                    uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    parent_id             uuid,
    name                  text NOT NULL CHECK (btrim(name) <> ''),
    description           text NOT NULL DEFAULT '',
    leader_employment_id  uuid,
    status                text NOT NULL DEFAULT 'active'
                          CHECK (status IN ('active', 'archived')),
    version               integer NOT NULL DEFAULT 1 CHECK (version > 0),
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now(),
    CHECK (parent_id IS NULL OR parent_id <> id),
    FOREIGN KEY (parent_id) REFERENCES departments (id)
);

-- Exactly one root department is created with the company; the database
-- prevents a second root. The service prevents archiving the root.
CREATE UNIQUE INDEX departments_one_root_uq
    ON departments ((true))
    WHERE parent_id IS NULL;

CREATE INDEX departments_parent_idx
    ON departments (parent_id);

CREATE TABLE positions (
    id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    title             text NOT NULL CHECK (btrim(title) <> ''),
    responsibilities  jsonb NOT NULL DEFAULT '[]'::jsonb
                      CHECK (jsonb_typeof(responsibilities) = 'array'),
    status            text NOT NULL DEFAULT 'active'
                      CHECK (status IN ('active', 'archived')),
    version           integer NOT NULL DEFAULT 1 CHECK (version > 0),
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_at        timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX positions_status_idx
    ON positions (status);

-- ---------------------------------------------------------------------------
-- Employments
-- ---------------------------------------------------------------------------
CREATE TABLE employments (
    id                    uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    -- A returning employee keeps the same Agent ID.
    agent_id              uuid NOT NULL REFERENCES agents(id),
    department_id         uuid NOT NULL,
    position_id           uuid NOT NULL,
    manager_employment_id uuid,
    status                text NOT NULL DEFAULT 'active'
                          CHECK (status IN ('active', 'suspended', 'ended')),
    joined_at             timestamptz NOT NULL DEFAULT now(),
    ended_at              timestamptz,
    version               integer NOT NULL DEFAULT 1 CHECK (version > 0),
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now(),

    -- "ended" requires an end timestamp; un-ended statuses must not have one.
    CONSTRAINT employments_status_ended_at_check CHECK (
        (status = 'ended' AND ended_at IS NOT NULL)
        OR (status IN ('active', 'suspended') AND ended_at IS NULL)
    ),
    CONSTRAINT employments_ended_after_joined_check CHECK (
        ended_at IS NULL OR ended_at >= joined_at
    ),
    CONSTRAINT employments_not_own_manager_check CHECK (
        manager_employment_id IS NULL OR manager_employment_id <> id
    ),

    UNIQUE (id, department_id),
    FOREIGN KEY (department_id) REFERENCES departments (id),
    FOREIGN KEY (position_id) REFERENCES positions (id),
    FOREIGN KEY (manager_employment_id) REFERENCES employments (id)
);

-- At most one un-ended employment per Agent (active or suspended).
CREATE UNIQUE INDEX employments_one_unended_per_agent_uq
    ON employments (agent_id)
    WHERE ended_at IS NULL;

-- At most one active manager-less (root) employment.
-- Existence of exactly one root when active employees exist, and the
-- reachability of every active employee from that root, are service checks.
CREATE UNIQUE INDEX employments_one_active_root_uq
    ON employments ((true))
    WHERE status = 'active' AND manager_employment_id IS NULL;

CREATE INDEX employments_agent_idx
    ON employments (agent_id);
CREATE INDEX employments_status_idx
    ON employments (status);
CREATE INDEX employments_department_idx
    ON employments (department_id);
CREATE INDEX employments_manager_idx
    ON employments (manager_employment_id)
    WHERE manager_employment_id IS NOT NULL;
CREATE INDEX employments_joined_idx
    ON employments (joined_at DESC);

-- Cross-table invariant: a department leader must be an employment that
-- belongs to that same department. Active status is checked by
-- the service (a DB check cannot see another row's status).
ALTER TABLE departments
    ADD CONSTRAINT departments_leader_is_department_member_fk
    FOREIGN KEY (leader_employment_id, id)
    REFERENCES employments (id, department_id);

-- ---------------------------------------------------------------------------
-- Append-only organization audit
-- ---------------------------------------------------------------------------
CREATE TABLE audit_records (
    id              uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    actor_type      text NOT NULL CHECK (actor_type IN ('human', 'agent', 'system')),
    actor_human_id  uuid REFERENCES human_principals(id),
    actor_agent_id  uuid REFERENCES agents(id),
    action          text NOT NULL CHECK (btrim(action) <> ''),
    target_type     text NOT NULL CHECK (btrim(target_type) <> ''),
    target_id       uuid NOT NULL,
    before          jsonb,
    after           jsonb,
    reason          text,
    request_id      uuid NOT NULL DEFAULT gen_random_uuid(),
    occurred_at     timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT audit_actor_shape_check CHECK (
        (actor_type = 'human'
            AND actor_human_id IS NOT NULL
            AND actor_agent_id IS NULL)
        OR (actor_type = 'agent'
            AND actor_agent_id IS NOT NULL
            AND actor_human_id IS NULL)
        OR (actor_type = 'system'
            AND actor_human_id IS NULL
            AND actor_agent_id IS NULL)
    )
);

CREATE INDEX audit_records_time_idx
    ON audit_records (occurred_at DESC, id);
CREATE INDEX audit_records_target_idx
    ON audit_records (target_type, target_id);
CREATE INDEX audit_records_request_id_idx
    ON audit_records (request_id);

-- ---------------------------------------------------------------------------
-- API idempotency records
-- Scope is the authenticated principal.
-- ---------------------------------------------------------------------------
CREATE TABLE api_idempotency_keys (
    principal_type    text NOT NULL
                      CHECK (principal_type IN ('human', 'agent')),
    principal_id      uuid NOT NULL,
    idempotency_key   text NOT NULL
                      CHECK (char_length(idempotency_key) BETWEEN 1 AND 200),
    request_method    text NOT NULL,
    request_path      text NOT NULL,
    request_hash      bytea NOT NULL
                      CHECK (octet_length(request_hash) = 32),
    state             text NOT NULL DEFAULT 'in_progress'
                      CHECK (state IN ('in_progress', 'completed')),
    response_status   integer,
    response_body     jsonb,
    created_at        timestamptz NOT NULL DEFAULT now(),
    completed_at      timestamptz,
    expires_at        timestamptz,
    PRIMARY KEY (principal_type, principal_id, idempotency_key),
    CONSTRAINT api_idempotency_state_check CHECK (
        (state = 'completed'
            AND response_status IS NOT NULL
            AND completed_at IS NOT NULL)
        OR (state = 'in_progress'
            AND response_status IS NULL
            AND completed_at IS NULL)
    ),
    CONSTRAINT api_idempotency_expiry_check CHECK (
        expires_at IS NULL OR expires_at >= created_at
    )
);

CREATE INDEX api_idempotency_expiry_idx
    ON api_idempotency_keys (expires_at)
    WHERE expires_at IS NOT NULL;

COMMIT;
