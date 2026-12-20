-- Only the latest *submitted* version returning to the same employment
-- can be used for rework. Never read an old workspace, prompt or model path.
CREATE FUNCTION returned_inputs(target_id uuid, epoch text) RETURNS jsonb
LANGUAGE plpgsql STABLE STRICT AS $$
DECLARE frozen jsonb; checkpoint text;
BEGIN
 IF btrim(epoch)='' THEN RETURN NULL; END IF;
 SELECT s.snapshots,convert_from(j.tool_session,'UTF8') INTO frozen,checkpoint
 FROM tasks t
 JOIN latest_submission l ON l.task_id=t.id
 JOIN task_submissions s ON s.task_id=t.id AND s.version=l.version
 JOIN task_events submitted ON submitted.task_id=t.id AND submitted.version=s.version
    AND submitted.action='submit' AND submitted.actor_employment=t.assignee
 JOIN task_events returned ON returned.task_id=t.id AND returned.version=s.version+1
    AND returned.action='return'
 JOIN runtime_jobs j ON j.task_id=t.id AND j.task_version=s.version-1
    AND j.employment_id=t.assignee AND j.purpose IN ('execute','integrate')
    AND j.state='done' AND j.tool_session IS NOT NULL
 WHERE t.id=target_id AND t.project_id IS NOT NULL AND t.state IN ('working','blocked')
   AND t.version>=returned.version AND s.snapshots<>'{}'::jsonb
   AND EXISTS(SELECT FROM active_project_members m WHERE m.project_id=t.project_id
              AND m.employee=t.assignee AND m.support_until IS NULL)
 ORDER BY j.updated_at DESC LIMIT 1;
 IF checkpoint IS JSON OBJECT WITH UNIQUE KEYS THEN
   IF json_typeof(checkpoint::json->'execution_epoch')='string'
      AND checkpoint::json->>'execution_epoch'=epoch THEN RETURN frozen; END IF;
 END IF;
 RETURN NULL;
EXCEPTION WHEN data_exception THEN RETURN NULL;
END $$;

CREATE FUNCTION task_review_conditions(target_id uuid, epoch text) RETURNS jsonb
LANGUAGE sql STABLE AS $$
 SELECT task_review_conditions(target_id) ||
   CASE WHEN returned_inputs(target_id,epoch) IS NOT NULL
        THEN '{"returned_snapshot_available":true}'::jsonb ELSE '{}'::jsonb END
$$;
