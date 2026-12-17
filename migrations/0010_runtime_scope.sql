-- Legacy free-form jobs are retained, but cannot safely be dispatched as scoped work.
ALTER TABLE runtime_jobs
    ADD COLUMN purpose text CHECK (purpose IN ('meeting','plan','execute','review','integrate')),
    ADD COLUMN task_id uuid REFERENCES tasks(id),
    ADD COLUMN task_version integer,
    ADD CHECK (purpose IS NULL OR (
        meeting_turn = (purpose='meeting') AND
        (task_id IS NULL) = meeting_turn AND (task_version IS NULL) = meeting_turn
    ));

-- Revalidate task ownership before inference, resume and progress writes.
CREATE VIEW scoped_runtime_jobs AS
SELECT j.*, e.agent_id
FROM runtime_jobs j
JOIN employments e ON e.id=j.employment_id AND e.status='active'
LEFT JOIN tasks t ON t.id=j.task_id AND t.version=j.task_version
LEFT JOIN tasks parent ON parent.id=t.parent_id
WHERE j.purpose='meeting'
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
