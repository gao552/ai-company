-- Attempts remain distinct when the same step is retried after an interruption.
CREATE TABLE work_attempts (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    job_id uuid NOT NULL REFERENCES runtime_jobs(id),
    step bigint NOT NULL,
    scope text NOT NULL,
    started_at timestamptz,
    finished_at timestamptz,
    action text,
    outcome text,
    job_state text,
    input_tokens bigint,
    output_tokens bigint,
    CHECK ((finished_at IS NULL) = (outcome IS NULL))
);
CREATE INDEX work_attempts_job ON work_attempts(job_id,step);
CREATE INDEX work_attempts_open ON work_attempts(job_id) WHERE finished_at IS NULL;

-- Only allowlisted tool identifiers and status metadata. No arguments or output.
CREATE TABLE work_tool_calls (
    id uuid PRIMARY KEY,
    attempt_id uuid NOT NULL REFERENCES work_attempts(id),
    tool text NOT NULL,
    started_at timestamptz NOT NULL,
    finished_at timestamptz,
    outcome text,
    exit_code integer,
    CHECK ((finished_at IS NULL) = (outcome IS NULL))
);
CREATE INDEX work_tool_attempt ON work_tool_calls(attempt_id,started_at);
