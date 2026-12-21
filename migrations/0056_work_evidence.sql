-- Give old and new task events stable handles, independent of later decisions.
ALTER TABLE task_events ADD COLUMN record_id uuid NOT NULL DEFAULT gen_random_uuid() UNIQUE;
CREATE INDEX submitted_events ON task_events(task_id,version) WHERE action='submit';

-- An evidence UUID still identifies exactly one original. Keep the existing
-- training FK and add real FKs for the three types of work record.
ALTER TABLE knowledge_evidence RENAME COLUMN record_id TO training_id;
ALTER TABLE knowledge_evidence DROP CONSTRAINT knowledge_evidence_pkey;
ALTER TABLE knowledge_evidence
    ALTER COLUMN training_id DROP NOT NULL,
    ADD COLUMN event_id uuid REFERENCES task_events(record_id),
    ADD COLUMN inspection_id uuid REFERENCES work_inspections(id),
    ADD COLUMN verification_id uuid REFERENCES delivery_checks(id);
ALTER TABLE knowledge_evidence
    ADD CHECK (num_nonnulls(training_id,event_id,inspection_id,verification_id)=1),
    ADD COLUMN record_id uuid GENERATED ALWAYS AS
        (coalesce(training_id,event_id,inspection_id,verification_id)) STORED,
    ADD PRIMARY KEY (agent_id,revision,record_id);

-- A discussion can intervene between submission and review. Resolve the last
-- submission at the time of the decision, never the current task or assignee.
CREATE VIEW work_records AS
SELECT e.record_id AS id,e.action AS kind,e.task_id,e.version AS task_version,
       s.version AS submission_version,NULL::int AS preview_version,
       s.actor_employment AS employee,e.actor_employment AS author,e.actor_human AS human,
       e.occurred_at,s.snapshot->>'objective' AS title,s.snapshot->>'criteria' AS criteria,
       s.snapshot->>'delivery' AS delivery,
       CASE WHEN e.action='approve' AND e.note='' THEN (
           SELECT CASE WHEN r.progress IS JSON OBJECT THEN
               CASE WHEN r.progress::jsonb->>'action'='approve' THEN r.progress::jsonb->>'progress' END
           END FROM runtime_jobs r WHERE r.task_id=e.task_id AND r.task_version=e.version-1
               AND r.purpose='review' AND r.employment_id=e.actor_employment AND r.state='done'
               ORDER BY r.updated_at DESC LIMIT 1
       ) ELSE nullif(e.note,'') END AS feedback,
       NULL::uuid AS snapshot,NULL::text AS question,NULL::jsonb AS report,
       d.sha256,d.outputs,d.snapshots
FROM task_events e
JOIN LATERAL (
    SELECT version,actor_employment,snapshot FROM task_events
    WHERE task_id=e.task_id AND version<=e.version AND action='submit'
    ORDER BY version DESC LIMIT 1
) s ON true
LEFT JOIN task_submissions d ON d.task_id=e.task_id AND d.version=s.version
WHERE e.action IN ('submit','return','approve','iterate')
UNION ALL
SELECT c.id,'verification',c.task_id,c.version,c.version,NULL,
       s.actor_employment,c.employee,c.owner_id,c.recorded_at,
       s.snapshot->>'objective',s.snapshot->>'criteria',s.snapshot->>'delivery',
       NULL,NULL,NULL,c.report,d.sha256,d.outputs,d.snapshots
FROM delivery_checks c JOIN task_events s USING(task_id,version)
JOIN task_submissions d USING(task_id,version)
UNION ALL
SELECT i.id,'inspection',s.task_id,s.task_version,NULL,s.version,
       s.employee,i.manager,NULL,i.feedback_at,s.objective,s.criteria,NULL,
       i.feedback,s.id,s.question,NULL,s.sha256,s.outputs,NULL
FROM work_inspections i JOIN work_snapshots s ON s.id=i.snapshot
WHERE i.feedback_at IS NOT NULL;

-- Only the employee who delivered that version and the author of the
-- observation/decision participated. Historical employments remain valid here.
CREATE FUNCTION personal_work(who uuid) RETURNS SETOF work_records LANGUAGE sql STABLE AS $$
    SELECT w.* FROM work_records w WHERE EXISTS (
        SELECT FROM employments e WHERE e.agent_id=who AND e.id IN (w.employee,w.author)
    )
$$;
