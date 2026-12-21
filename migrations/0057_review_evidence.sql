-- A review is one task event. Read its own note, never a runtime job.
-- Require the exact submission, even if a later version has valid outputs.
CREATE OR REPLACE VIEW work_records AS
SELECT e.record_id AS id,e.action AS kind,e.task_id,e.version AS task_version,
       s.version AS submission_version,NULL::int AS preview_version,
       s.actor_employment AS employee,e.actor_employment AS author,e.actor_human AS human,
       e.occurred_at,s.snapshot->>'objective' AS title,s.snapshot->>'criteria' AS criteria,
       s.snapshot->>'delivery' AS delivery,
       nullif(e.note,'') AS feedback,
       NULL::uuid AS snapshot,NULL::text AS question,NULL::jsonb AS report,
       d.sha256,d.outputs,d.snapshots
FROM task_events e
JOIN LATERAL (
    SELECT version,actor_employment,snapshot FROM task_events
    WHERE task_id=e.task_id AND version<=e.version AND action='submit'
    ORDER BY version DESC LIMIT 1
) s ON true
JOIN task_submissions d ON d.task_id=e.task_id AND d.version=s.version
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

-- Remove only unusable evidence links. Task events remain the audit trail,
-- and the employee's conclusions and other sources keep their versions.
DELETE FROM knowledge_evidence k
WHERE k.event_id IS NOT NULL AND NOT EXISTS (
    SELECT FROM work_records w WHERE w.id=k.event_id
      AND w.kind IN ('submit','return','approve','iterate')
);
