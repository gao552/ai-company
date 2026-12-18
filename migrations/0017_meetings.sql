CREATE TABLE meetings (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    host uuid NOT NULL REFERENCES employments(id),
    kind text NOT NULL CHECK (kind IN ('kickoff','coordination','delivery','ad_hoc')),
    topic text NOT NULL CHECK (btrim(topic)<>''),
    starts_at timestamptz NOT NULL,
    ends_at timestamptz NOT NULL CHECK (ends_at>starts_at),
    participants uuid[] NOT NULL CHECK (host=ANY(participants)),
    accepted uuid[] NOT NULL CHECK (host=ANY(accepted) AND accepted <@ participants),
    cancelled boolean NOT NULL DEFAULT false,
    task_id uuid REFERENCES tasks(id),
    task_version integer,
    CHECK ((task_id IS NULL)=(task_version IS NULL))
);
CREATE INDEX meetings_upcoming ON meetings(ends_at) WHERE NOT cancelled;
CREATE UNIQUE INDEX scheduled_kickoff ON meetings(task_id,task_version)
    WHERE NOT cancelled AND task_id IS NOT NULL;
ALTER TABLE runtime_jobs ADD COLUMN meeting_id uuid REFERENCES meetings(id);
CREATE UNIQUE INDEX meeting_turn_once ON runtime_jobs(meeting_id,employment_id)
    WHERE meeting_id IS NOT NULL;

CREATE VIEW current_kickoffs AS
SELECT m.* FROM meetings m JOIN tasks t ON m.task_id=t.id AND m.task_version=t.version
WHERE NOT m.cancelled AND t.state='working' AND t.pending_kickoff IS NOT NULL AND t.assignee=m.host;

CREATE OR REPLACE VIEW scoped_runtime_jobs AS
SELECT j.id,j.employment_id,j.prompt,j.meeting_turn,j.progress,j.state,j.queue_position,
       j.steps,j.input_tokens,j.output_tokens,j.updated_at,j.purpose,j.task_id,j.task_version,e.agent_id
FROM runtime_jobs j
JOIN employments e ON e.id=j.employment_id AND e.status='active'
LEFT JOIN tasks t ON t.id=j.task_id AND t.version=j.task_version
LEFT JOIN tasks parent ON parent.id=t.parent_id
LEFT JOIN meetings m ON m.id=j.meeting_id
WHERE (j.purpose='meeting' AND (j.meeting_id IS NULL OR
       (NOT m.cancelled AND now() >= m.starts_at AND now() < m.ends_at
        AND EXISTS (SELECT 1 FROM employments h WHERE h.id=m.host AND h.status='active'))))
   OR (j.purpose='kickoff' AND t.autonomous AND t.state='working' AND t.pending_kickoff IS NOT NULL
       AND EXISTS (SELECT 1 FROM employments leader WHERE leader.id=t.assignee AND leader.status='active')
       AND (t.assignee=e.id OR e.manager_employment_id=t.assignee)
       AND EXISTS (SELECT 1 FROM current_kickoffs k WHERE k.task_id=t.id
                   AND e.id=ANY(k.participants) AND k.starts_at<=now() AND now()<k.ends_at))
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

-- Only booked, still authorized participants can speak or contribute minutes.
CREATE OR REPLACE VIEW autonomous_kickoff AS
SELECT t.id,t.version,t.assignee,e.id AS speaker,j.state,j.progress
FROM current_kickoffs k JOIN tasks t ON t.id=k.task_id
JOIN employments e ON e.status='active' AND e.id=ANY(k.participants)
    AND (e.id=t.assignee OR e.manager_employment_id=t.assignee)
JOIN employments leader ON leader.id=t.assignee AND leader.status='active'
LEFT JOIN runtime_jobs j ON j.task_id=t.id AND j.task_version=t.version
    AND j.employment_id=e.id AND j.purpose='kickoff'
WHERE k.starts_at<=now() AND now()<k.ends_at;
