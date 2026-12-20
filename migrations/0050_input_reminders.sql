-- One optional agenda item covers the entire dispatch. The title is public
-- in the lab: keep individual requests in the recipient's private inbox.
ALTER TABLE employee_plans ADD COLUMN input_reminder boolean NOT NULL DEFAULT false,
    ADD CHECK (NOT input_reminder OR (automatic AND task_id IS NOT NULL
        AND consultation IS NULL AND pattern_id IS NULL));
CREATE UNIQUE INDEX open_input_reminder ON employee_plans(employment_id,task_id)
    WHERE input_reminder AND closed_at IS NULL;

-- A dedicated notice already wakes the recipient. Do not also fire unrelated
-- personal "on message" subscriptions, or infer an action from arbitrary text.
ALTER TABLE employee_messages ADD COLUMN input_task_id uuid REFERENCES tasks(id),
    ADD CHECK (input_task_id IS NULL OR system_notice);
CREATE INDEX pending_input_request_messages ON employee_messages(input_task_id,recipient_id)
    WHERE input_task_id IS NOT NULL AND acknowledged_at IS NULL;

CREATE VIEW pending_input_requests AS
SELECT m.id,h.parent_id,h.manager,h.task_id,h.employee,m.body,m.sent_at
FROM employee_messages m JOIN input_handoff_children h
    ON m.input_task_id=h.task_id AND m.sender_id=h.employee AND m.recipient_id=h.manager
WHERE m.input_task_id IS NOT NULL AND m.acknowledged_at IS NULL;

-- The reviewer works on a child's result, but forwards the parent's inputs.
-- A task-linked personal agenda can belong to either a manager or a worker.
CREATE VIEW input_reminder_scope AS
SELECT j.id,j.employment_id,j.purpose,j.state,j.steps,t.id AS task_id,
       coalesce(ap.input_reminder,false) AS reminder
FROM scoped_runtime_jobs j
JOIN tasks w ON w.id=j.task_id AND w.autonomous
JOIN tasks t ON t.id=CASE WHEN j.purpose IN ('review','unblock') THEN w.parent_id ELSE w.id END
    AND t.assignee=j.employment_id AND t.autonomous
LEFT JOIN employee_plans ap ON ap.job_id=j.id
WHERE j.purpose IN ('plan','execute','integrate','review','unblock','agenda')
  AND (j.purpose<>'agenda' OR (ap.task_id=t.id AND ap.consultation IS NULL
       AND ap.support_origin IS NULL AND NOT ap.premeeting
       AND NOT EXISTS(SELECT FROM project_members i WHERE i.invitation=ap.id)))
  AND (t.project_id IS NULL OR EXISTS(SELECT FROM active_project_members m
       WHERE m.project_id=t.project_id AND m.department_id=t.project_department_id
       AND m.employee=j.employment_id AND m.support_until IS NULL));

-- Check the actual source, not just a similar label chosen for a sibling's
-- output. Whole assignments already inherit their execution inputs.
-- Original integration slots already have a consumer: the parent integrator.
CREATE FUNCTION unassigned_inputs(work_id uuid) RETURNS SETOF text LANGUAGE sql STABLE AS $$
    SELECT i.input_name FROM effective_inputs i
    WHERE i.target=work_id AND i.required_at IN ('execute','delivery') AND NOT EXISTS (
        SELECT FROM tasks c JOIN effective_inputs f ON f.target=c.id
        WHERE c.parent_id=work_id AND c.state<>'declined' AND f.input_name=i.input_name
          AND f.source=i.source AND f.output_name=i.output_name
    )
$$;
