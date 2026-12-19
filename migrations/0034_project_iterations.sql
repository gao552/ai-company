-- Preserve the exact bytes behind typed handoffs independently of a team's
-- mutable working folder, branch names, or choice of version-control software.
ALTER TABLE task_submissions ADD COLUMN snapshots jsonb NOT NULL DEFAULT '{}'::jsonb
  CHECK(jsonb_typeof(snapshots)='object');
ALTER TABLE projects ADD COLUMN selected_stage uuid REFERENCES tasks(id);
ALTER TABLE tasks ADD COLUMN base_stage uuid REFERENCES tasks(id);

CREATE TABLE project_issues(
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    project_id uuid NOT NULL REFERENCES projects(id),
    task_id uuid NOT NULL REFERENCES tasks(id),
    reported_version integer NOT NULL,
    reporter uuid REFERENCES employments(id),
    description text NOT NULL CHECK (length(btrim(description)) BETWEEN 1 AND 4000),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    resolved_version integer,
    resolved_at timestamptz,
    FOREIGN KEY(task_id,reported_version) REFERENCES task_events(task_id,version),
    CHECK ((resolved_version IS NULL)=(resolved_at IS NULL))
);
CREATE INDEX issue_by_task ON project_issues(task_id);
UPDATE projects p SET selected_stage=(SELECT t.id FROM tasks t
    JOIN task_events ev ON ev.task_id=t.id AND ev.version=t.version
    WHERE t.project_id=p.id AND t.parent_id IS NULL AND t.state='completed'
    ORDER BY ev.occurred_at DESC LIMIT 1);

-- Existing approvals are immutable. A later round consumes a selected snapshot.
CREATE FUNCTION project_stage_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.project_id IS NULL THEN RETURN NEW; END IF;
    IF TG_OP='INSERT' AND NEW.parent_id IS NULL THEN
        SELECT selected_stage INTO NEW.base_stage FROM projects WHERE id=NEW.project_id FOR UPDATE;
        IF EXISTS(SELECT FROM tasks WHERE project_id=NEW.project_id AND parent_id IS NULL
                  AND state NOT IN ('completed','declined')) THEN
            RAISE EXCEPTION 'another stage is in progress' USING ERRCODE='23514';
        END IF;
    ELSIF TG_OP='UPDATE' AND NEW.state='completed' AND OLD.state<>'completed' THEN
        IF NEW.parent_id IS NULL THEN
            UPDATE projects SET selected_stage=NEW.id WHERE id=NEW.project_id;
        END IF;
        UPDATE project_issues SET resolved_version=NEW.version,resolved_at=now()
            WHERE task_id=NEW.id AND resolved_at IS NULL AND reported_version<NEW.version;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER project_stages BEFORE INSERT OR UPDATE OF state ON tasks
    FOR EACH ROW EXECUTE FUNCTION project_stage_change();

-- Only direct peers can be reopened by the same manager. Their owners decide
-- how to adapt their own subordinate work.
CREATE VIEW task_consumers AS
SELECT prerequisite AS source,task_id AS target FROM task_dependencies
UNION SELECT b.source,b.target FROM task_bindings b JOIN tasks s ON s.id=b.source
      JOIN tasks t ON t.id=b.target WHERE t.parent_id=s.parent_id;
CREATE FUNCTION impacted_tasks(origin uuid) RETURNS SETOF uuid LANGUAGE sql STABLE AS $$
    WITH RECURSIVE affected(id) AS (
        SELECT origin UNION SELECT c.target FROM task_consumers c JOIN affected a ON c.source=a.id
    ) SELECT id FROM affected WHERE id<>origin
$$;
