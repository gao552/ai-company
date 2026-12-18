ALTER TABLE tasks ADD COLUMN autonomous boolean NOT NULL DEFAULT false
    CHECK (NOT autonomous OR brief IS NOT NULL);
CREATE INDEX autonomous_tasks ON tasks(state) WHERE autonomous AND state <> 'completed';
CREATE INDEX runtime_task_jobs ON runtime_jobs(task_id,task_version,purpose,employment_id);

-- Keep private tool_session bytes out of the scope view.
ALTER TABLE runtime_jobs DROP CONSTRAINT runtime_jobs_purpose_check;
ALTER TABLE runtime_jobs ADD CONSTRAINT runtime_jobs_purpose_check
    CHECK (purpose IN ('meeting','plan','execute','review','integrate','reflect','kickoff'));

CREATE OR REPLACE VIEW scoped_runtime_jobs AS
SELECT j.id,j.employment_id,j.prompt,j.meeting_turn,j.progress,j.state,j.queue_position,
       j.steps,j.input_tokens,j.output_tokens,j.updated_at,j.purpose,j.task_id,j.task_version,e.agent_id
FROM runtime_jobs j
JOIN employments e ON e.id=j.employment_id AND e.status='active'
LEFT JOIN tasks t ON t.id=j.task_id AND t.version=j.task_version
LEFT JOIN tasks parent ON parent.id=t.parent_id
WHERE j.purpose='meeting'
   OR (j.purpose='kickoff' AND t.autonomous AND t.state='working' AND t.pending_kickoff IS NOT NULL
       AND EXISTS (SELECT 1 FROM employments leader WHERE leader.id=t.assignee AND leader.status='active')
       AND (t.assignee=e.id OR e.manager_employment_id=t.assignee))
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

-- Current assignees and active direct reports contribute one kickoff turn each.
CREATE VIEW autonomous_kickoff AS
SELECT t.id,t.version,t.assignee,e.id AS speaker,j.state,j.progress
FROM tasks t JOIN employments e ON e.status='active'
    AND (e.id=t.assignee OR e.manager_employment_id=t.assignee)
JOIN employments leader ON leader.id=t.assignee AND leader.status='active'
LEFT JOIN runtime_jobs j ON j.task_id=t.id AND j.task_version=t.version
    AND j.employment_id=e.id AND j.purpose='kickoff'
WHERE t.autonomous AND t.state='working' AND t.pending_kickoff IS NOT NULL;

CREATE VIEW autonomous_actions AS
WITH desired AS (
    SELECT t.id,t.version,
        CASE WHEN t.state='submitted' THEN p.assignee ELSE COALESCE(t.assignee,t.candidate) END AS actor,
        CASE WHEN t.state='proposed' THEN 'accept'
             WHEN t.state='submitted' THEN 'review'
             WHEN EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=t.id) THEN 'integrate'
             WHEN EXISTS (SELECT 1 FROM employments e WHERE e.manager_employment_id=t.assignee AND e.status='active')
               OR EXISTS (SELECT 1 FROM departments d WHERE d.leader_employment_id=t.assignee AND d.status='active')
                THEN 'plan'
             ELSE 'execute' END AS purpose
    FROM tasks t LEFT JOIN tasks p ON p.id=t.parent_id
    WHERE t.autonomous AND t.pending_kickoff IS NULL AND (
        t.state='proposed' OR (t.state='submitted' AND p.state='working') OR
        (t.state='working' AND t.candidate IS NULL
         AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=t.id AND c.state<>'completed')
         AND NOT EXISTS (SELECT 1 FROM task_dependencies d JOIN tasks s ON s.id=d.prerequisite
                         WHERE d.task_id=t.id AND s.state<>'completed')
         AND NOT EXISTS (SELECT 1 FROM resolved_inputs r WHERE r.target=t.id AND r.value IS NULL)))
)
SELECT d.id,d.version,d.actor,d.purpose,j.id AS job,j.progress
FROM desired d JOIN employments e ON e.id=d.actor AND e.status='active'
LEFT JOIN scoped_runtime_jobs j ON j.task_id=d.id AND j.task_version=d.version
    AND j.purpose=d.purpose AND j.employment_id=d.actor
WHERE j.id IS NULL OR (j.state='done' AND d.purpose IN ('execute','integrate','review'))
UNION ALL
SELECT id,version,speaker,'kickoff',NULL,NULL FROM autonomous_kickoff WHERE state IS NULL
UNION ALL
SELECT id,version,assignee,'minutes',NULL,string_agg(speaker::text || ' ' || progress, E'\n' ORDER BY speaker)
FROM autonomous_kickoff GROUP BY id,version,assignee HAVING count(*)=count(*) FILTER (WHERE state='done');
