-- An employee may prepare a draft before a required handoff arrives. Only
-- the employee can submit again after seeing the accepted version.
ALTER TABLE runtime_jobs ADD COLUMN handoff_draft text,
    ADD COLUMN handoff_versions jsonb, ADD COLUMN handoff_waiting boolean NOT NULL DEFAULT false;
ALTER TABLE task_submissions ADD COLUMN handoff_versions jsonb;

-- The version is that of the immutable submission, not the task's current
-- event number. A reference is visible, but never a delivery prerequisite.
CREATE VIEW live_handoffs AS
SELECT f.target,
       jsonb_object_agg(f.input_name,f.value) FILTER (WHERE f.value IS NOT NULL) AS contents,
       jsonb_object_agg(f.input_name,CASE WHEN f.value IS NOT NULL THEN l.version END) AS versions,
       jsonb_object_agg(f.input_name,l.version) FILTER (WHERE f.required_at<>'reference') AS required_versions,
       bool_or(f.required_at='execute' AND f.value IS NULL) AS pending_start,
       bool_or(f.required_at<>'reference' AND f.value IS NULL) AS pending_delivery
FROM forwarded_inputs f LEFT JOIN latest_submission l ON l.task_id=f.source
GROUP BY f.target;

-- Late transfers can affect a job that already has a saved session.
CREATE VIEW handoff_ready_jobs AS
SELECT j.* FROM ready_runtime_jobs j
WHERE j.purpose NOT IN ('execute','integrate') OR NOT EXISTS (
    SELECT FROM live_handoffs h WHERE h.target=j.task_id
    AND (h.pending_start OR (j.purpose='integrate' AND h.pending_delivery))
);
