ALTER TABLE runtime_jobs DROP CONSTRAINT runtime_jobs_purpose_check;
ALTER TABLE runtime_jobs ADD CONSTRAINT runtime_jobs_purpose_check
    CHECK (purpose IN ('meeting','plan','execute','review','integrate','reflect','kickoff','unblock'));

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
   ));

CREATE OR REPLACE VIEW autonomous_actions AS
WITH desired AS (
    SELECT t.id,t.version,
        CASE WHEN t.state IN ('submitted','blocked') THEN p.assignee ELSE COALESCE(t.assignee,t.candidate) END AS actor,
        CASE WHEN t.state='proposed' THEN 'accept'
             WHEN t.state='submitted' THEN 'review'
             WHEN t.state='blocked' THEN 'unblock'
             WHEN EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=t.id) THEN 'integrate'
             WHEN EXISTS (SELECT 1 FROM employments e WHERE e.manager_employment_id=t.assignee AND e.status='active')
               OR EXISTS (SELECT 1 FROM departments d WHERE d.leader_employment_id=t.assignee AND d.status='active')
                THEN 'plan'
             ELSE 'execute' END AS purpose
    FROM tasks t LEFT JOIN tasks p ON p.id=t.parent_id
    WHERE t.autonomous AND (t.pending_kickoff IS NULL OR
        (t.state='working' AND NOT EXISTS (SELECT 1 FROM employments r
          WHERE r.manager_employment_id=t.assignee AND r.status='active'))) AND (
        t.state='proposed' OR (t.state IN ('submitted','blocked') AND p.state='working') OR
        (t.state='working' AND t.candidate IS NULL
         AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=t.id AND c.state<>'completed')
         AND NOT EXISTS (SELECT 1 FROM task_dependencies d JOIN tasks s ON s.id=d.prerequisite
                         WHERE d.task_id=t.id AND s.state<>'completed')
         AND NOT EXISTS (SELECT 1 FROM resolved_inputs r WHERE r.target=t.id AND r.value IS NULL
             AND (r.required_at='execute' OR EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=t.id)))))
)
SELECT d.id,d.version,d.actor,d.purpose,j.id AS job,j.progress
FROM desired d JOIN employments e ON e.id=d.actor AND e.status='active'
LEFT JOIN scoped_runtime_jobs j ON j.task_id=d.id AND j.task_version=d.version
    AND j.purpose=d.purpose AND j.employment_id=d.actor
WHERE j.id IS NULL OR (j.state='done' AND d.purpose IN ('execute','integrate','review','unblock'))
UNION ALL
SELECT id,version,speaker,'kickoff',NULL,NULL FROM autonomous_kickoff WHERE state IS NULL
UNION ALL
SELECT id,version,assignee,'minutes',NULL,string_agg(speaker::text || ' ' || progress, E'\n' ORDER BY speaker)
FROM autonomous_kickoff GROUP BY id,version,assignee HAVING count(*)=count(*) FILTER (WHERE state='done');

-- A staffing decision is actionable only after the requested team actually changed.
CREATE VIEW staffed_plans AS
SELECT t.id,t.assignee,t.version
FROM tasks t JOIN scoped_runtime_jobs j ON j.task_id=t.id AND j.purpose='plan'
WHERE t.autonomous AND t.pending_kickoff IS NULL AND j.state='waiting'
 AND EXISTS (SELECT 1 FROM hiring_requests h WHERE h.related_task_id=t.id
             AND h.requester_employment_id=t.assignee AND h.status='fulfilled')
 AND NOT EXISTS (SELECT 1 FROM hiring_requests h WHERE h.related_task_id=t.id AND h.status='pending')
 AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=t.id)
 AND EXISTS (SELECT 1 FROM employments r WHERE r.manager_employment_id=t.assignee AND r.status='active'
             AND NOT (j.prompt::jsonb->'direct_reports' @> jsonb_build_array(jsonb_build_object('id',r.id))));

-- Only an unchanged, whole assignment inherits interface metadata. Never expose sibling drafts.
CREATE VIEW whole_assignments AS
SELECT c.id,c.parent_id FROM tasks c JOIN tasks p ON c.parent_id=p.id
WHERE p.autonomous AND c.brief=p.brief AND c.objective=p.objective AND c.criteria=p.criteria
AND NOT EXISTS (SELECT 1 FROM tasks other WHERE other.parent_id=p.id AND other.id<>c.id);

CREATE VIEW delivery_contracts AS
WITH RECURSIVE contracts(task_id,direction,name,kind,phase) AS (
   (SELECT target,'input',input_name,kind,required_at FROM task_bindings
    UNION SELECT source,'output',output_name,kind,required_at FROM task_bindings)
   UNION
   SELECT w.id,d.direction,d.name,d.kind,d.phase FROM contracts d JOIN whole_assignments w ON w.parent_id=d.task_id
)
SELECT * FROM contracts;
