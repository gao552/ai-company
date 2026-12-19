-- A project may commission several departments. No membership edge crosses a
-- department. Record the original department so a transfer cannot move a team.
ALTER TABLE project_members
    ADD COLUMN department_id uuid REFERENCES departments(id),
    ADD COLUMN commission uuid REFERENCES tasks(id);
UPDATE project_members m SET department_id=e.department_id
FROM projects p JOIN employments e ON e.id=p.lead WHERE m.project_id=p.id;
DROP INDEX project_one_lead;
ALTER TABLE project_members
    ALTER COLUMN department_id SET NOT NULL,
    ADD UNIQUE(project_id,department_id,employee),
    ADD FOREIGN KEY(project_id,department_id,reports_to)
        REFERENCES project_members(project_id,department_id,employee),
    ADD CHECK (reports_to IS NULL OR commission IS NULL);
CREATE UNIQUE INDEX project_department_lead ON project_members(project_id,department_id)
    WHERE reports_to IS NULL;

CREATE OR REPLACE VIEW active_project_members AS
SELECT m.* FROM project_members m JOIN employments e ON e.id=m.employee
JOIN projects p ON p.id=m.project_id
JOIN departments d ON d.id=m.department_id AND d.status='active'
WHERE p.archived_at IS NULL AND m.status='active' AND e.status='active'
AND e.department_id=m.department_id AND (m.support_until IS NULL OR m.support_until>now());

-- A department order is possible only along BOTH the department tree and the
-- existing management line. It never authorizes a peer or a rank-and-file hire.
CREATE VIEW department_commissions AS
SELECT m.project_id,m.employee AS supervisor,child.id AS department_id,head.id AS recipient
FROM active_project_members m
JOIN departments parent ON parent.id=m.department_id AND parent.leader_employment_id=m.employee
JOIN departments child ON child.parent_id=parent.id AND child.status='active'
JOIN employments head ON head.id=child.leader_employment_id AND head.status='active'
    AND head.department_id=child.id AND head.manager_employment_id=m.employee
WHERE m.reports_to IS NULL AND NOT EXISTS(
    SELECT FROM project_members prior WHERE prior.project_id=m.project_id
      AND prior.department_id=child.id AND prior.reports_to IS NULL AND prior.employee<>head.id);

CREATE FUNCTION check_project_team() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE current_department uuid;
BEGIN
    IF NEW.status='left' THEN RETURN NEW; END IF;
    SELECT department_id INTO current_department FROM employments WHERE id=NEW.employee AND status='active' FOR SHARE;
    IF NEW.department_id IS NULL THEN NEW.department_id:=current_department; END IF;
    IF NEW.department_id IS DISTINCT FROM current_department OR current_department IS NULL THEN
        RAISE EXCEPTION 'invalid team department' USING ERRCODE='23514';
    END IF;
    IF NEW.reports_to IS NULL THEN
        IF NOT EXISTS(SELECT FROM projects WHERE id=NEW.project_id AND lead=NEW.employee)
           AND NOT EXISTS(SELECT FROM tasks t JOIN department_commissions c ON c.project_id=t.project_id
              AND c.supervisor=t.assignee WHERE t.id=NEW.commission AND t.project_id=NEW.project_id
              AND c.recipient=NEW.employee AND t.state IN ('working','blocked')) THEN
            RAISE EXCEPTION 'missing department commission' USING ERRCODE='23514';
        END IF;
    ELSIF NOT EXISTS(SELECT FROM active_project_members m WHERE m.project_id=NEW.project_id
            AND m.employee=NEW.reports_to AND m.department_id=current_department AND m.support_until IS NULL) THEN
        RAISE EXCEPTION 'invalid team supervisor' USING ERRCODE='23514';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER project_team_guard BEFORE INSERT OR UPDATE OF employee,department_id,reports_to,status,commission
    ON project_members FOR EACH ROW EXECUTE FUNCTION check_project_team();

CREATE OR REPLACE VIEW pending_project_invitations AS
SELECT m.employee,m.project_id,p.name,m.reports_to,m.support_until,m.invitation,ap.job_id
FROM project_members m JOIN projects p ON p.id=m.project_id
JOIN employee_plans ap ON ap.id=m.invitation
JOIN employments e ON e.id=m.employee AND e.department_id=m.department_id AND e.status='active'
JOIN active_project_members manager ON manager.project_id=m.project_id AND manager.employee=m.reports_to
WHERE m.status='invited' AND p.archived_at IS NULL AND ap.closed_at IS NULL
  AND (m.support_until IS NULL OR m.support_until>now());

-- The local roster drives team meetings. Planning additionally exposes formal
-- orders to directly subordinate departments, without pre-enrolling them.
CREATE FUNCTION task_recipients(work_id uuid, supervisor uuid) RETURNS SETOF uuid
LANGUAGE sql STABLE AS $$
    SELECT task_reports(work_id,supervisor)
    UNION ALL
    SELECT c.recipient FROM tasks t JOIN department_commissions c ON c.project_id=t.project_id
    WHERE t.id=work_id AND c.supervisor=$2
$$;
ALTER TABLE tasks ADD COLUMN project_department_id uuid REFERENCES departments(id);
UPDATE tasks t SET project_department_id=m.department_id FROM project_members m
WHERE t.project_id=m.project_id AND coalesce(t.assignee,t.candidate)=m.employee;

CREATE OR REPLACE FUNCTION check_project_assignment() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE parent_project uuid; supervisor uuid; dept uuid;
BEGIN
    IF NEW.parent_id IS NOT NULL THEN
        SELECT project_id,assignee INTO parent_project,supervisor FROM tasks WHERE id=NEW.parent_id;
        IF NEW.project_id IS DISTINCT FROM parent_project THEN
            RAISE EXCEPTION 'project mismatch' USING ERRCODE='23514';
        END IF;
    END IF;
    IF NEW.project_id IS NULL THEN RETURN NEW; END IF;
    IF TG_OP='UPDATE' THEN
        NEW.project_department_id:=OLD.project_department_id;
    ELSE
        SELECT department_id INTO dept FROM active_project_members
        WHERE project_id=NEW.project_id AND employee=coalesce(NEW.assignee,NEW.candidate);
        NEW.project_department_id:=dept;
    END IF;
    IF NEW.project_department_id IS NULL OR NOT EXISTS(
        SELECT FROM projects p WHERE p.id=NEW.project_id AND p.archived_at IS NULL
        AND (NEW.parent_id IS NOT NULL OR p.owner_id=NEW.human_reviewer)
        AND (NEW.brief->'source'->>'id')::uuid=p.id) OR EXISTS(
        SELECT FROM unnest(ARRAY[NEW.candidate,NEW.assignee]) who WHERE who IS NOT NULL AND NOT EXISTS(
            SELECT FROM active_project_members m JOIN projects p ON p.id=m.project_id
            WHERE m.project_id=NEW.project_id AND m.employee=who AND m.support_until IS NULL
            AND m.department_id=NEW.project_department_id
            AND ((NEW.parent_id IS NULL AND m.employee=p.lead) OR
                (NEW.parent_id IS NOT NULL AND who IN (SELECT task_recipients(NEW.parent_id,supervisor))))))
    THEN RAISE EXCEPTION 'invalid department assignment' USING ERRCODE='23514'; END IF;
    RETURN NEW;
END $$;
DROP TRIGGER project_assignment ON tasks;
CREATE TRIGGER project_assignment BEFORE INSERT OR UPDATE OF candidate,assignee,project_id,parent_id,project_department_id
    ON tasks FOR EACH ROW EXECUTE FUNCTION check_project_assignment();
