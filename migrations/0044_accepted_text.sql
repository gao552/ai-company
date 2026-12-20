-- A waiting parent should reconsider when a previously summary-only
-- child document becomes available in full. No effect on unrelated tasks.
CREATE OR REPLACE FUNCTION task_review_conditions(target_id uuid, epoch text) RETURNS jsonb
LANGUAGE sql STABLE AS $$
 SELECT task_review_conditions(target_id) ||
   CASE WHEN returned_inputs(target_id,epoch) IS NOT NULL
        THEN '{"returned_snapshot_available":true}'::jsonb ELSE '{}'::jsonb END ||
   CASE WHEN EXISTS(
     SELECT FROM tasks c JOIN latest_submission s ON s.task_id=c.id
     CROSS JOIN LATERAL jsonb_each(s.outputs) o
     WHERE c.parent_id=target_id AND c.state='completed'
       AND jsonb_typeof(o.value)='string' AND char_length(o.value #>> '{}')>1024
   ) THEN '{"full_child_text_available":true}'::jsonb ELSE '{}'::jsonb END
$$;
