-- A new owner revision changes context, never an employee's task state.
CREATE TABLE project_policies (
 project_id uuid PRIMARY KEY REFERENCES projects(id),
 revision integer NOT NULL CHECK (revision>0),
 notice text NOT NULL CHECK (char_length(btrim(notice)) BETWEEN 1 AND 2400),
 approvals jsonb NOT NULL CHECK (jsonb_typeof(approvals)='object'),
 published_at timestamptz NOT NULL DEFAULT now()
);

-- Fingerprint only the work this task depends on. Do not disclose sibling
-- outputs or identities to the manager doing the recheck.
CREATE FUNCTION task_review_conditions(target_id uuid) RETURNS jsonb
LANGUAGE sql STABLE AS $$
 SELECT jsonb_build_object(
   'policy_revision',coalesce(p.revision,0),
   'accepted_inputs',(SELECT count(*) FROM resolved_inputs r WHERE r.target=t.id AND r.value IS NOT NULL),
   'total_inputs',(SELECT count(*) FROM resolved_inputs r WHERE r.target=t.id),
   'upstream',md5(coalesce((SELECT string_agg(concat(s.id,s.version,s.state),',' ORDER BY s.id)
     FROM tasks s WHERE s.id IN (
       SELECT source FROM resolved_inputs WHERE target=t.id
       UNION SELECT prerequisite FROM task_dependencies WHERE task_id=t.id
       UNION SELECT id FROM tasks WHERE parent_id=t.id)),'')))
 FROM tasks t LEFT JOIN project_policies p ON p.project_id=t.project_id
 WHERE t.id=target_id AND t.project_id IS NOT NULL
$$;

ALTER TABLE runtime_jobs ADD COLUMN reviewed_conditions jsonb;
UPDATE runtime_jobs SET reviewed_conditions=task_review_conditions(task_id)
WHERE purpose IN ('unblock','integrate') AND state='waiting' AND owner_request IS NULL;
CREATE INDEX review_waiting_jobs ON runtime_jobs(task_id)
 WHERE state='waiting' AND purpose IN ('unblock','integrate') AND reviewed_conditions IS NOT NULL;
