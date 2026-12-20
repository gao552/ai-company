-- The only transferable object is an input of the immediate parent task.
-- No user-provided source task, output handle or payload is stored here.
CREATE TABLE task_input_transfers (
    target uuid NOT NULL REFERENCES tasks(id),
    input_name text NOT NULL CHECK (input_name ~ '^[A-Za-z0-9_]{1,100}$'),
    required_at text NOT NULL CHECK (required_at IN ('execute','delivery','reference')),
    manager uuid NOT NULL REFERENCES employments(id),
    employee uuid NOT NULL REFERENCES employments(id),
    forwarded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY(target,input_name),
    CHECK (manager<>employee)
);

-- The transfer records the original decision. Reading it requires current
-- authority, including after a transfer of responsibility or a change of team.
CREATE VIEW input_handoff_parties AS
SELECT p.id AS parent_id,p.assignee AS manager,c.id AS task_id,e.id AS employee,
       c.objective,c.state,p.state AS parent_state
FROM tasks p JOIN tasks c ON c.parent_id=p.id AND c.project_id IS NOT DISTINCT FROM p.project_id
JOIN employments h ON h.id=p.assignee AND h.status='active'
JOIN employments e ON e.id=coalesce(c.assignee,c.candidate) AND e.status='active'
WHERE p.autonomous AND c.autonomous AND h.id<>e.id
  AND e.id IN (SELECT task_recipients(p.id,h.id))
  AND (p.project_id IS NULL OR (
    EXISTS(SELECT FROM active_project_members m WHERE m.project_id=p.project_id
        AND m.employee=h.id AND m.department_id=p.project_department_id AND m.support_until IS NULL)
    AND EXISTS(SELECT FROM active_project_members m WHERE m.project_id=c.project_id
        AND m.employee=e.id AND m.department_id=c.project_department_id AND m.support_until IS NULL)));

CREATE VIEW input_handoff_children AS
SELECT parent_id,manager,task_id,employee,objective,state FROM input_handoff_parties
WHERE parent_state IN ('working','blocked') AND state IN ('proposed','working','blocked');

-- Follow each edge from the original binding. A whole assignment continues to
-- inherit execute inputs. A scoped assignment gets only explicitly chosen names.
-- Loss of access withholds the value without relaxing a required dependency.
CREATE VIEW input_routes AS
WITH RECURSIVE routes AS (
    SELECT b.*,false AS forwarded,true AS permitted FROM task_bindings b
    UNION ALL
    SELECT c.id,r.input_name,r.source,r.output_name,r.kind,
           CASE WHEN w.id IS NOT NULL AND r.required_at='execute' THEN 'execute'
                ELSE f.required_at END,
           r.forwarded OR f.target IS NOT NULL,
           r.permitted AND (NOT r.forwarded AND f.target IS NULL OR
               EXISTS(SELECT FROM input_handoff_parties a WHERE a.task_id=c.id))
    FROM routes r JOIN tasks c ON c.parent_id=r.target
    LEFT JOIN whole_assignments w ON w.id=c.id
    LEFT JOIN task_input_transfers f ON f.target=c.id AND f.input_name=r.input_name
    WHERE (f.target IS NOT NULL OR (w.id IS NOT NULL AND r.required_at='execute'))
      AND NOT EXISTS(SELECT FROM task_bindings other
                     WHERE other.target=c.id AND other.input_name=r.input_name)
)
SELECT * FROM routes;

CREATE VIEW input_values AS
SELECT r.target,r.input_name,r.source,r.output_name,r.kind,r.required_at,
       CASE WHEN r.permitted AND t.state='completed' THEN s.outputs->r.output_name END AS value,
       r.forwarded
FROM input_routes r JOIN tasks t ON t.id=r.source
LEFT JOIN latest_submission s ON s.task_id=t.id;

CREATE VIEW effective_inputs AS
SELECT target,input_name,source,output_name,kind,required_at,value FROM input_values;
CREATE VIEW forwarded_inputs AS
SELECT target,input_name,source,output_name,kind,required_at,value FROM input_values WHERE forwarded;
CREATE OR REPLACE VIEW resolved_inputs AS
SELECT * FROM effective_inputs WHERE required_at<>'reference';

-- Integration placeholders and output contracts still propagate over whole
-- assignments. An explicit input replaces the placeholder of the same name.
CREATE OR REPLACE VIEW delivery_contracts AS
WITH RECURSIVE contracts(task_id,direction,name,kind,phase) AS (
    (SELECT target,'input',input_name,kind,required_at FROM task_bindings
     UNION SELECT source,'output',output_name,kind,required_at FROM task_bindings)
    UNION
    SELECT w.id,d.direction,d.name,d.kind,d.phase FROM contracts d
    JOIN whole_assignments w ON w.parent_id=d.task_id
), extra AS (
    SELECT target,input_name,kind,required_at FROM input_routes WHERE forwarded
)
SELECT * FROM contracts c WHERE c.direction='output' OR NOT EXISTS(
    SELECT FROM extra x WHERE x.target=c.task_id AND x.input_name=c.name)
UNION ALL SELECT target,'input',input_name,kind,required_at FROM extra;

-- An ordinary sibling binding must never shadow a transfer added earlier.
CREATE FUNCTION check_input_name() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS(SELECT FROM task_input_transfers f WHERE f.target=NEW.target AND f.input_name=NEW.input_name)
    THEN
        RAISE EXCEPTION 'input already forwarded' USING ERRCODE='23514',CONSTRAINT='input_already_forwarded';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER input_already_forwarded BEFORE INSERT OR UPDATE OF target,input_name ON task_bindings
    FOR EACH ROW EXECUTE FUNCTION check_input_name();
