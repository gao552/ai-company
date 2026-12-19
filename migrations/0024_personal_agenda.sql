-- A personal plan belongs to an appointment. The clock and the employee API
-- work independently of whether an inference worker has been enabled.
CREATE TABLE employee_plans (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    employment_id uuid NOT NULL REFERENCES employments(id),
    request_id uuid NOT NULL,
    task_id uuid REFERENCES tasks(id),
    title text NOT NULL CHECK (btrim(title) <> ''),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    due_at timestamptz,
    wake_on text CHECK (wake_on IN ('message','progress')),
    automatic boolean NOT NULL,
    ready_at timestamptz,
    reason text CHECK (reason IN ('time','message','progress')),
    message_id uuid REFERENCES employee_messages(id),
    job_id uuid UNIQUE REFERENCES runtime_jobs(id),
    closed_at timestamptz,
    outcome text CHECK (outcome IN ('done','cancelled','obsolete')),
    note text,
    UNIQUE (employment_id,request_id),
    CHECK (due_at IS NOT NULL OR wake_on IS NOT NULL),
    CHECK (wake_on IS DISTINCT FROM 'progress' OR task_id IS NOT NULL),
    CHECK ((ready_at IS NULL) = (reason IS NULL)),
    CHECK ((closed_at IS NULL) = (outcome IS NULL)),
    CHECK (job_id IS NULL OR (automatic AND ready_at IS NOT NULL))
);
CREATE INDEX employee_plans_pending ON employee_plans(employment_id,due_at) WHERE closed_at IS NULL;
CREATE INDEX agenda_task_events ON task_events(task_id,occurred_at);
ALTER TABLE employee_messages ADD COLUMN system_notice boolean NOT NULL DEFAULT false;
ALTER TABLE project_dialogues ALTER COLUMN scope_task DROP NOT NULL;

ALTER TABLE runtime_jobs DROP CONSTRAINT runtime_jobs_purpose_check;
ALTER TABLE runtime_jobs ADD CONSTRAINT runtime_jobs_purpose_check
    CHECK (purpose IN ('agenda','meeting','plan','execute','review','integrate','reflect','kickoff','unblock'));
ALTER TABLE runtime_jobs DROP CONSTRAINT runtime_jobs_check;
ALTER TABLE runtime_jobs ADD CONSTRAINT runtime_jobs_check CHECK (
    purpose IS NULL OR (meeting_turn=(purpose='meeting') AND
    (task_id IS NULL)=(task_version IS NULL) AND
    (purpose='agenda' OR (task_id IS NULL)=meeting_turn))
);

-- Preserve the existing job scopes. A personal plan never grants access to
-- someone else's assignment, even if it was transferred after the alarm rang.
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
   OR (j.purpose='unblock' AND t.autonomous AND t.state='blocked' AND parent.assignee=e.id AND parent.state='working')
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
   ))
   OR (j.purpose='agenda' AND EXISTS (
       SELECT FROM employee_plans a WHERE a.job_id=j.id AND a.employment_id=e.id
         AND a.closed_at IS NULL AND a.task_id IS NOT DISTINCT FROM j.task_id
         AND (a.task_id IS NULL OR (t.assignee=e.id AND t.state IN ('working','blocked')))
   ));
