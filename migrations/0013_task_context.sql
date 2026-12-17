-- Source revisions are append-only in the owner API. Task snapshots contain
-- selected fragments only, never the complete source or a meeting transcript.
CREATE TABLE requirement_versions (
    id uuid NOT NULL,
    version integer NOT NULL CHECK (version > 0),
    owner_id uuid NOT NULL REFERENCES human_principals(id),
    document jsonb NOT NULL CHECK (jsonb_typeof(document) = 'object'),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (id, version)
);
ALTER TABLE tasks ADD COLUMN brief jsonb CHECK (jsonb_typeof(brief) = 'object');

ALTER TABLE runtime_jobs DROP CONSTRAINT runtime_jobs_purpose_check;
ALTER TABLE runtime_jobs ADD CONSTRAINT runtime_jobs_purpose_check
    CHECK (purpose IN ('meeting','plan','execute','review','integrate','reflect'));

CREATE OR REPLACE VIEW scoped_runtime_jobs AS
SELECT j.*, e.agent_id
FROM runtime_jobs j
JOIN employments e ON e.id=j.employment_id AND e.status='active'
LEFT JOIN tasks t ON t.id=j.task_id AND t.version=j.task_version
LEFT JOIN tasks parent ON parent.id=t.parent_id
WHERE j.purpose='meeting'
   OR (j.purpose='reflect' AND t.state='completed' AND t.assignee=e.id)
   OR (j.purpose='review' AND t.state='submitted' AND parent.assignee=e.id)
   OR (t.assignee=e.id AND t.state='working' AND (
       j.purpose='plan'
       OR (j.purpose='execute' AND t.pending_kickoff IS NULL
           AND NOT EXISTS (SELECT 1 FROM tasks child WHERE child.parent_id=t.id)
           AND NOT EXISTS (SELECT 1 FROM departments WHERE leader_employment_id=e.id AND status='active')
           AND NOT EXISTS (SELECT 1 FROM employments WHERE manager_employment_id=e.id AND status='active'))
       OR (j.purpose='integrate' AND t.pending_kickoff IS NULL
           AND EXISTS (SELECT 1 FROM tasks child WHERE child.parent_id=t.id)
           AND NOT EXISTS (SELECT 1 FROM tasks child WHERE child.parent_id=t.id AND child.state<>'completed'))
   ));
