-- Scheduling limits affect automated workers only. Keep the human work queue,
-- appointment rules, meeting order and the project calendar independent.
CREATE TABLE project_automation (
    project_id uuid PRIMARY KEY REFERENCES projects(id),
    revision integer NOT NULL CHECK (revision>0),
    paused boolean NOT NULL,
    slots integer CHECK (slots BETWEEN 1 AND 1024),
    token_limit bigint CHECK (token_limit>0),
    idle_minutes integer NOT NULL CHECK (idle_minutes>0)
);
ALTER TABLE runtime_jobs ADD COLUMN failures integer NOT NULL DEFAULT 0,
    ADD COLUMN enqueued_at timestamptz NOT NULL DEFAULT now();
UPDATE runtime_jobs SET failures=1 WHERE state='failed';
CREATE FUNCTION count_run_failures() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.state='failed' AND OLD.state<>'failed' THEN
        NEW.failures=OLD.failures+1;
        NEW.updated_at=clock_timestamp();
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER failed_runs BEFORE UPDATE OF state ON runtime_jobs
    FOR EACH ROW EXECUTE FUNCTION count_run_failures();

-- Follow the work that caused an invitation, consultation, assistance request
-- or discussion. Company-wide duties have no project and consume no project quota.
CREATE VIEW job_projects AS
WITH assigned AS (
    SELECT j.id,coalesce(t.project_id,inv.project_id,src.project_id,
        consult.id,opening.id) AS project_id
    FROM runtime_jobs j
    LEFT JOIN tasks t ON t.id=j.task_id
    LEFT JOIN employee_plans a ON a.job_id=j.id
    LEFT JOIN project_members inv ON inv.invitation=a.id
    LEFT JOIN runtime_jobs origin ON origin.id=a.support_origin
    LEFT JOIN tasks src ON src.id=origin.task_id
    LEFT JOIN projects consult ON consult.id=a.consultation
    LEFT JOIN projects opening ON j.purpose='meeting' AND j.meeting_id IS NULL AND
        opening.id::text=CASE WHEN j.prompt IS JSON OBJECT THEN j.prompt::jsonb->>'opening' END
)
SELECT a.id,coalesce(a.project_id,scope.project_id,initiator.project_id) AS project_id
FROM assigned a JOIN runtime_jobs j ON j.id=a.id
LEFT JOIN project_dialogues d ON d.id=j.meeting_id
LEFT JOIN tasks scope ON scope.id=d.scope_task
LEFT JOIN assigned initiator ON initiator.id=d.origin;

CREATE VIEW project_usage AS
SELECT p.id AS project_id,coalesce(c.revision,0) AS revision,
       coalesce(c.paused,false) AS paused,c.slots,c.token_limit,
       coalesce(c.idle_minutes,30) AS idle_minutes,coalesce(u.tokens,0) AS tokens,
       p.archived_at IS NULL AND NOT coalesce(c.paused,false)
        AND (c.token_limit IS NULL OR coalesce(u.tokens,0)<c.token_limit) AS enabled
FROM projects p LEFT JOIN project_automation c ON c.project_id=p.id
LEFT JOIN (
    SELECT x.project_id,sum(j.input_tokens+j.output_tokens)::bigint AS tokens
    FROM job_projects x JOIN runtime_jobs j ON x.id=j.id WHERE x.project_id IS NOT NULL
    GROUP BY x.project_id
) u ON u.project_id=p.id;

-- Checked again at dispatch after the employee queue has been read.
CREATE FUNCTION eligible_workers(occupied uuid[]) RETURNS TABLE(id uuid)
LANGUAGE sql STABLE AS $$
    SELECT x.id FROM job_projects x LEFT JOIN project_usage u ON u.project_id=x.project_id
    WHERE x.project_id IS NULL OR (u.enabled AND
       (u.slots IS NULL OR cardinality(array_positions(occupied,x.project_id))<u.slots))
$$;

-- A technical failure or an independent pause can be retried explicitly.
-- Decisions still owned by a person or a meeting are never bypassed.
CREATE VIEW restartable_jobs AS
SELECT j.id FROM runtime_jobs j JOIN scoped_runtime_jobs s ON s.id=j.id
WHERE (j.state='failed' OR (j.state='waiting' AND j.purpose IN ('execute','integrate','review','unblock')))
    AND j.owner_request IS NULL
    AND NOT EXISTS(SELECT FROM project_dialogues d WHERE d.origin=j.id AND d.blocking AND d.closed_at IS NULL)
    AND NOT EXISTS(SELECT FROM employee_plans a WHERE a.support_origin=j.id AND a.support_step=j.steps AND a.closed_at IS NULL)
    AND NOT EXISTS(SELECT FROM hiring_requests h WHERE h.related_task_id=j.task_id AND h.status='pending');

-- Only outstanding relationships are shown. A request for assistance does
-- not delegate the originating task to the helper.
CREATE VIEW project_waits AS
WITH edges AS (
    SELECT task_id AS target,prerequisite AS source,'dependency' AS kind FROM task_dependencies
    UNION SELECT target,source,'input' FROM resolved_inputs WHERE value IS NULL
    UNION SELECT parent_id,id,'child' FROM tasks WHERE parent_id IS NOT NULL AND state<>'submitted'
)
SELECT a.project_id,a.id AS task,a.assignee AS employee,b.id AS source,
       coalesce(b.assignee,b.candidate) AS awaiting,e.kind
FROM edges e JOIN tasks a ON a.id=e.target JOIN tasks b ON b.id=e.source
WHERE a.project_id=b.project_id AND a.state IN ('working','proposed','blocked')
    AND b.state<>'completed'
UNION ALL
SELECT a.project_id,a.id,a.assignee,b.id,b.assignee,
       CASE WHEN a.state='blocked' THEN 'blocked' ELSE 'review' END
FROM tasks a LEFT JOIN tasks b ON b.id=a.parent_id WHERE a.state IN ('blocked','submitted')
UNION ALL
SELECT t.project_id,j.task_id,j.employment_id,NULL,a.employment_id,'support'
FROM employee_plans a JOIN live_support l ON l.id=a.id JOIN runtime_jobs j ON j.id=a.support_origin
JOIN tasks t ON t.id=j.task_id
UNION ALL
SELECT x.project_id,r.task_id,r.employment_id,NULL,j.employment_id,'discussion'
FROM project_dialogues d JOIN runtime_jobs r ON r.id=d.origin JOIN job_projects x ON x.id=r.id
JOIN runtime_jobs j ON j.meeting_id=d.id AND j.state<>'done'
WHERE d.closed_at IS NULL AND d.blocking
UNION ALL
SELECT x.project_id,j.task_id,j.employment_id,NULL,prev.employment_id,'speaker'
FROM runtime_jobs j JOIN job_projects x ON x.id=j.id
CROSS JOIN LATERAL jsonb_array_elements_text(
  CASE WHEN j.purpose='meeting' AND j.prompt IS JSON OBJECT AND
   jsonb_typeof(j.prompt::jsonb->'prior_jobs')='array' THEN j.prompt::jsonb->'prior_jobs' END
) prior(job)
JOIN runtime_jobs prev ON prev.id::text=prior.job AND prev.state<>'done'
JOIN job_projects other ON other.id=prev.id AND other.project_id=x.project_id
WHERE j.state='ready'
UNION ALL
SELECT t.project_id,t.id,k.speaker,NULL,prev.speaker,'speaker'
FROM kickoff_speakers k JOIN kickoff_speakers prev ON prev.id=k.id AND prev.ordinal<k.ordinal
JOIN tasks t ON t.id=k.id WHERE k.state IS DISTINCT FROM 'done' AND prev.state IS DISTINCT FROM 'done';
