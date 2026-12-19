-- Stable, human-readable, collision-resistant names survive employee renames.
-- A folder is a work location. It grants no membership or task authority.
CREATE TABLE project_folders (
    project_id uuid NOT NULL REFERENCES projects(id),
    department_id uuid NOT NULL REFERENCES departments(id),
    group_lead uuid REFERENCES employments(id),
    segment text NOT NULL CHECK (segment ~ '^(dept|group)-[^/\\:]+-[0-9a-f]{12}$'),
    UNIQUE NULLS NOT DISTINCT (project_id,department_id,group_lead),
    UNIQUE (project_id,segment)
);

CREATE FUNCTION folder_segment(kind text,label text,entity uuid) RETURNS text
LANGUAGE sql IMMUTABLE AS $$
    SELECT kind||'-'||left(regexp_replace(label,'[[:cntrl:]<>:"/\\|?*]','_','g'),32)
        ||'-'||left(replace(entity::text,'-',''),12)
$$;

CREATE FUNCTION seed_project_folders() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO project_folders(project_id,department_id,segment)
    SELECT NEW.id,id,folder_segment('dept',name,id) FROM departments WHERE status='active';
    RETURN NEW;
END $$;
CREATE TRIGGER seed_folders AFTER INSERT ON projects FOR EACH ROW EXECUTE FUNCTION seed_project_folders();

INSERT INTO project_folders(project_id,department_id,segment)
SELECT p.id,d.id,folder_segment('dept',d.name,d.id) FROM projects p CROSS JOIN departments d
WHERE p.archived_at IS NULL AND d.status='active';

CREATE FUNCTION ensure_member_folder() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.status<>'active' OR NEW.support_until IS NOT NULL THEN RETURN NEW; END IF;
    INSERT INTO project_folders(project_id,department_id,segment)
    SELECT NEW.project_id,id,folder_segment('dept',name,id) FROM departments WHERE id=NEW.department_id
    ON CONFLICT (project_id,department_id,group_lead) DO NOTHING;
    INSERT INTO project_folders(project_id,department_id,group_lead,segment)
    SELECT m.project_id,m.department_id,m.employee,folder_segment('group',a.name,m.employee)
    FROM project_members m JOIN employments e ON m.employee=e.id JOIN agents a ON a.id=e.agent_id
    WHERE m.project_id=NEW.project_id AND m.employee=NEW.reports_to AND m.reports_to IS NOT NULL
    ON CONFLICT (project_id,department_id,group_lead) DO NOTHING;
    RETURN NEW;
END $$;
CREATE TRIGGER member_folder AFTER INSERT OR UPDATE OF status,reports_to ON project_members
    FOR EACH ROW EXECUTE FUNCTION ensure_member_folder();

INSERT INTO project_folders(project_id,department_id,group_lead,segment)
SELECT DISTINCT m.project_id,m.department_id,m.employee,folder_segment('group',a.name,m.employee)
FROM active_project_members m JOIN active_project_members r ON r.project_id=m.project_id AND r.reports_to=m.employee
JOIN employments e ON m.employee=e.id JOIN agents a ON a.id=e.agent_id
WHERE m.reports_to IS NOT NULL AND r.support_until IS NULL;

CREATE VIEW employee_folders AS
SELECT m.project_id,m.employee,d.segment AS department_dir,coalesce(own.segment,team.segment) AS group_dir
FROM active_project_members m
JOIN project_folders d ON d.project_id=m.project_id AND d.department_id=m.department_id AND d.group_lead IS NULL
LEFT JOIN project_folders own ON own.project_id=m.project_id AND own.department_id=m.department_id AND own.group_lead=m.employee
LEFT JOIN project_folders team ON team.project_id=m.project_id AND team.department_id=m.department_id AND team.group_lead=m.reports_to
WHERE m.support_until IS NULL;
