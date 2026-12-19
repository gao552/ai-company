-- A support request is a private, bounded consultation. It confers no
-- membership or ownership, even when its recipient runs an independent check.
ALTER TABLE employee_plans
    ADD COLUMN support_origin uuid REFERENCES runtime_jobs(id),
    ADD COLUMN support_step bigint,
    ADD COLUMN support_until timestamptz,
    ADD COLUMN support_department uuid REFERENCES departments(id),
    ADD COLUMN support_tools boolean NOT NULL DEFAULT false,
    ADD CHECK ((support_origin IS NULL AND support_step IS NULL AND support_until IS NULL
          AND support_department IS NULL AND NOT support_tools)
        OR (support_origin IS NOT NULL AND support_step IS NOT NULL AND support_until IS NOT NULL
          AND support_department IS NOT NULL AND consultation IS NOT NULL AND NOT allow_sharing));
CREATE UNIQUE INDEX support_recipient ON employee_plans(support_origin,support_step,employment_id)
    WHERE support_origin IS NOT NULL;
CREATE VIEW live_support AS
SELECT p.id FROM employee_plans p JOIN runtime_jobs j ON p.support_origin=j.id AND p.support_step=j.steps
JOIN tasks t ON t.id=j.task_id AND t.version=j.task_version
JOIN employments e ON e.id=p.employment_id AND e.department_id=p.support_department AND e.status='active'
JOIN active_project_members m ON m.project_id=t.project_id AND m.employee=j.employment_id
WHERE p.closed_at IS NULL AND p.support_until>now() AND j.state='waiting';

CREATE OR REPLACE VIEW meeting_readers AS
    SELECT id AS material_id,author AS employment_id FROM meeting_materials WHERE author IS NOT NULL
    UNION ALL
    SELECT l.material_id,j.employment_id FROM material_shares l JOIN runtime_jobs j ON j.id=l.opening_job
    UNION ALL
    SELECT l.material_id,p.employment_id FROM material_shares l JOIN employee_plans p ON p.id=l.plan_id
        WHERE p.support_origin IS NULL OR p.id IN (SELECT id FROM live_support)
    UNION ALL
    SELECT l.material_id,unnest(m.accepted) FROM material_shares l JOIN meetings m ON m.id=l.meeting_id
        WHERE NOT m.cancelled;

CREATE OR REPLACE VIEW scoped_runtime_jobs AS
SELECT j.id,j.employment_id,j.prompt,j.meeting_turn,j.progress,j.state,j.queue_position,
       j.steps,j.input_tokens,j.output_tokens,j.updated_at,j.purpose,j.task_id,j.task_version,e.agent_id
FROM runtime_jobs j
JOIN employments e ON e.id=j.employment_id AND e.status='active'
LEFT JOIN tasks t ON t.id=j.task_id AND t.version=j.task_version
LEFT JOIN tasks parent ON parent.id=t.parent_id
LEFT JOIN meetings m ON m.id=j.meeting_id
WHERE (t.project_id IS NULL OR EXISTS(SELECT FROM active_project_members am
    WHERE am.project_id=t.project_id AND am.employee=j.employment_id AND am.support_until IS NULL))
 AND ((j.purpose='meeting' AND (j.meeting_id IS NULL OR
       (NOT m.cancelled AND now() >= m.starts_at AND now() < m.ends_at
        AND EXISTS (SELECT 1 FROM employments h WHERE h.id=m.host AND h.status='active'))))
   OR (j.purpose='kickoff' AND t.autonomous AND t.state='working' AND t.pending_kickoff IS NOT NULL
       AND EXISTS (SELECT 1 FROM employments leader WHERE leader.id=t.assignee AND leader.status='active')
       AND (t.assignee=e.id OR e.id IN (SELECT task_reports(t.id,t.assignee)))
       AND EXISTS (SELECT 1 FROM current_kickoffs k WHERE k.task_id=t.id
                   AND e.id=ANY(k.participants) AND k.starts_at<=now() AND now()<k.ends_at))
   OR (j.purpose='reflect' AND t.state='completed' AND t.assignee=e.id)
   OR (j.purpose='unblock' AND t.autonomous AND t.state='blocked' AND parent.assignee=e.id AND parent.state='working')
   OR (j.purpose='review' AND t.state='submitted' AND parent.assignee=e.id)
   OR (t.assignee=e.id AND t.state='working' AND (
       j.purpose='plan'
       OR (j.purpose='execute' AND t.pending_kickoff IS NULL
           AND NOT EXISTS (SELECT 1 FROM tasks child WHERE child.parent_id=t.id)
           AND NOT task_manager(t.id,e.id))
       OR (j.purpose='integrate' AND t.pending_kickoff IS NULL
           AND EXISTS (SELECT 1 FROM tasks child WHERE child.parent_id=t.id)
           AND NOT EXISTS (SELECT 1 FROM tasks child WHERE child.parent_id=t.id AND child.state<>'completed'))
   ))
   OR (j.purpose='agenda' AND EXISTS (
       SELECT FROM employee_plans a WHERE a.job_id=j.id AND a.employment_id=e.id
         AND a.closed_at IS NULL AND a.task_id IS NOT DISTINCT FROM j.task_id
         AND NOT EXISTS(SELECT FROM project_members i WHERE i.invitation=a.id AND NOT EXISTS(
              SELECT FROM pending_project_invitations inv WHERE inv.invitation=i.invitation))
         AND (a.support_origin IS NULL OR a.id IN (SELECT id FROM live_support))
         AND (a.task_id IS NULL OR (t.assignee=e.id AND t.state IN ('working','blocked')))
   )));
