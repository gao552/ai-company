-- A supplied value replaces an edge, never an upstream submission. Keep the
-- original binding in the project audit and the decision in task_events.
ALTER TABLE task_bindings ALTER COLUMN source DROP NOT NULL,
    ADD COLUMN owner_value jsonb,
    ADD COLUMN owner_version integer,
    ADD CONSTRAINT supplied_input CHECK (
       (source IS NOT NULL AND owner_value IS NULL AND owner_version IS NULL)
       OR (source IS NULL AND owner_value IS NOT NULL AND owner_version IS NOT NULL
           AND ((kind='integer' AND jsonb_typeof(owner_value)='number')
             OR (kind='text' AND jsonb_typeof(owner_value)='string')))),
    ADD FOREIGN KEY (target,owner_version) REFERENCES task_events(task_id,version)
        DEFERRABLE INITIALLY DEFERRED;

CREATE OR REPLACE VIEW input_routes AS
WITH RECURSIVE routes AS (
    SELECT b.target,b.input_name,b.source,b.output_name,b.kind,b.required_at,
           false AS forwarded,true AS permitted,b.owner_value,b.owner_version,b.target AS binding_task FROM task_bindings b
    UNION ALL
    SELECT c.id,r.input_name,r.source,r.output_name,r.kind,
           CASE WHEN w.id IS NOT NULL AND r.required_at='execute' THEN 'execute'
                ELSE f.required_at END,
           r.forwarded OR f.target IS NOT NULL,
           r.permitted AND (NOT r.forwarded AND f.target IS NULL OR
               EXISTS(SELECT FROM input_handoff_parties a WHERE a.task_id=c.id)),
           r.owner_value,r.owner_version,r.binding_task
    FROM routes r JOIN tasks c ON c.parent_id=r.target
    LEFT JOIN whole_assignments w ON w.id=c.id
    LEFT JOIN task_input_transfers f ON f.target=c.id AND f.input_name=r.input_name
    WHERE (f.target IS NOT NULL OR (w.id IS NOT NULL AND r.required_at='execute'))
      AND NOT EXISTS(SELECT FROM task_bindings other
                     WHERE other.target=c.id AND other.input_name=r.input_name)
)
SELECT * FROM routes;

CREATE OR REPLACE VIEW input_values AS
SELECT r.target,r.input_name,r.source,r.output_name,r.kind,r.required_at,
       CASE WHEN r.permitted THEN coalesce(r.owner_value,
           CASE WHEN t.state='completed' THEN s.outputs->r.output_name END) END AS value,
       r.forwarded,r.owner_version
FROM input_routes r LEFT JOIN tasks t ON t.id=r.source
LEFT JOIN latest_submission s ON s.task_id=t.id;

-- Negative versions distinguish an owner decision from a submission, even
-- when both events happen to have the same version number.
CREATE OR REPLACE VIEW live_handoffs AS
SELECT f.target,
       jsonb_object_agg(f.input_name,f.value) FILTER (WHERE f.value IS NOT NULL) AS contents,
       jsonb_object_agg(f.input_name,CASE WHEN f.value IS NOT NULL THEN coalesce(-f.owner_version,l.version) END) AS versions,
       jsonb_object_agg(f.input_name,coalesce(-f.owner_version,l.version)) FILTER (WHERE f.required_at<>'reference') AS required_versions,
       bool_or(f.required_at='execute' AND f.value IS NULL) AS pending_start,
       bool_or(f.required_at<>'reference' AND f.value IS NULL) AS pending_delivery
FROM input_values f LEFT JOIN latest_submission l ON l.task_id=f.source
WHERE f.forwarded GROUP BY f.target;
