-- Whole delegates need execution values. Integration slots belong to the binding target.
CREATE OR REPLACE VIEW resolved_inputs AS
WITH RECURSIVE bindings AS (
    SELECT * FROM task_bindings
    UNION ALL
    SELECT w.id,b.input_name,b.source,b.output_name,b.kind,b.required_at
    FROM bindings b JOIN whole_assignments w ON w.parent_id=b.target
    WHERE b.required_at='execute'
)
SELECT b.*,CASE WHEN t.state='completed' THEN s.outputs->b.output_name END AS value
FROM bindings b JOIN tasks t ON t.id=b.source
LEFT JOIN latest_submission s ON s.task_id=t.id;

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
         AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=t.id AND c.state<>'completed')))
)
SELECT d.id,d.version,d.actor,d.purpose,j.id AS job,j.progress
FROM desired d JOIN employments e ON e.id=d.actor AND e.status='active'
LEFT JOIN scoped_runtime_jobs j ON j.task_id=d.id AND j.task_version=d.version
    AND j.purpose=d.purpose AND j.employment_id=d.actor
WHERE (j.id IS NULL OR (j.state='done' AND d.purpose IN ('execute','integrate','review','unblock')))
  AND (d.purpose NOT IN ('execute','integrate') OR (
      NOT EXISTS (SELECT 1 FROM task_dependencies dep JOIN tasks s ON s.id=dep.prerequisite
                  WHERE dep.task_id=d.id AND s.state<>'completed')
      AND NOT EXISTS (SELECT 1 FROM resolved_inputs r WHERE r.target=d.id AND r.value IS NULL
                      AND (r.required_at='execute' OR d.purpose='integrate'))))
UNION ALL
SELECT id,version,speaker,'kickoff',NULL,NULL FROM autonomous_kickoff WHERE state IS NULL
UNION ALL
SELECT id,version,assignee,'minutes',NULL,string_agg(speaker::text || ' ' || progress, E'\n' ORDER BY speaker)
FROM autonomous_kickoff GROUP BY id,version,assignee HAVING count(*)=count(*) FILTER (WHERE state='done');
