-- Inspections are advisory. A preview has its own revision number and is
-- never inserted into task_submissions, task_events or the dependency graph.
CREATE TABLE work_snapshots (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    task_id uuid NOT NULL REFERENCES tasks(id),
    task_version integer NOT NULL CHECK (task_version>0),
    version integer NOT NULL CHECK (version>0),
    employee uuid NOT NULL REFERENCES employments(id),
    manager uuid NOT NULL REFERENCES employments(id),
    objective text NOT NULL,
    criteria text NOT NULL,
    outputs jsonb NOT NULL CHECK (jsonb_typeof(outputs)='object' AND outputs<>'{}'),
    sha256 text NOT NULL,
    passive boolean NOT NULL,
    requested boolean NOT NULL,
    question text CHECK (question IS NULL OR (requested AND char_length(question) BETWEEN 1 AND 500)),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    CHECK (employee<>manager AND NOT (passive AND requested)),
    UNIQUE (task_id,version),
    UNIQUE (id,task_id,employee,manager)
);

-- A manager can ask to see a result before the employee has anything to
-- show. The next preview fills the pending request; no worker is paused.
CREATE TABLE work_inspections (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    task_id uuid NOT NULL REFERENCES tasks(id),
    task_version integer NOT NULL CHECK (task_version>0),
    manager uuid NOT NULL REFERENCES employments(id),
    employee uuid NOT NULL REFERENCES employments(id),
    snapshot uuid,
    scheduled boolean NOT NULL DEFAULT false,
    opened_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    feedback text CHECK (char_length(feedback) BETWEEN 1 AND 2000),
    feedback_at timestamptz,
    CHECK (employee<>manager AND (feedback IS NULL)=(feedback_at IS NULL)),
    CHECK (snapshot IS NOT NULL OR (feedback IS NULL AND NOT scheduled)),
    FOREIGN KEY (snapshot,task_id,employee,manager)
        REFERENCES work_snapshots(id,task_id,employee,manager)
);
CREATE UNIQUE INDEX one_pending_inspection ON work_inspections(task_id,manager,employee)
    WHERE snapshot IS NULL;
CREATE UNIQUE INDEX scheduled_inspection ON work_inspections(snapshot) WHERE scheduled;
CREATE INDEX recent_passive_snapshot ON work_snapshots(task_id,manager,employee,task_version,version DESC)
    WHERE passive;
CREATE INDEX recent_work_feedback ON work_inspections(task_id,employee,feedback_at DESC)
    WHERE feedback_at IS NOT NULL;
ALTER TABLE employee_plans ADD COLUMN inspection_snapshot uuid UNIQUE REFERENCES work_snapshots(id),
    ADD CHECK (inspection_snapshot IS NULL OR (automatic AND task_id IS NOT NULL
        AND NOT input_reminder AND consultation IS NULL AND pattern_id IS NULL));
ALTER TABLE runtime_jobs ADD COLUMN inspection_id uuid REFERENCES work_inspections(id),
    ADD COLUMN inspection_offset bigint NOT NULL DEFAULT 0 CHECK (inspection_offset>=0);

-- A submission can race a pending inspection. Keep the requested version
-- readable to exactly the original parties while they retain their roles.
CREATE VIEW visible_work_snapshots AS
SELECT s.*,h.parent_id,t.version AS current_task_version
FROM work_snapshots s JOIN input_handoff_parties h
    ON h.task_id=s.task_id AND h.employee=s.employee AND h.manager=s.manager
JOIN tasks t ON t.id=s.task_id AND t.assignee=s.employee;

-- Task-bound inspection stays within that task. An ordinary personal
-- appointment may check work across the manager's active assignments.
CREATE VIEW inspection_jobs AS
WITH eligible AS (
    SELECT id,employment_id,purpose,state,steps,task_id FROM input_reminder_scope
    UNION ALL
    SELECT j.id,j.employment_id,j.purpose,j.state,j.steps,j.task_id
    FROM scoped_runtime_jobs j JOIN employee_plans a ON a.job_id=j.id
    WHERE j.purpose='agenda' AND j.task_id IS NULL AND a.consultation IS NULL
      AND a.support_origin IS NULL AND NOT a.premeeting
      AND NOT EXISTS(SELECT FROM project_members i WHERE i.invitation=a.id)
)
SELECT j.*,r.inspection_offset,p.inspection_snapshot IS NOT NULL AS reminder,
       coalesce(r.inspection_id,q.id) AS selection
FROM eligible j JOIN runtime_jobs r ON r.id=j.id
LEFT JOIN employee_plans p ON p.job_id=j.id
LEFT JOIN work_inspections q ON q.snapshot=p.inspection_snapshot AND q.scheduled
    AND q.manager=j.employment_id;
