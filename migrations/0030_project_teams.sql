-- Projects are independent of company reporting lines. The project UUID is the
-- source shared by consultations, opening turns and requirement revisions.
CREATE TABLE projects (
    id uuid PRIMARY KEY,
    owner_id uuid NOT NULL REFERENCES human_principals(id),
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 200),
    lead uuid NOT NULL REFERENCES employments(id),
    created_at timestamptz NOT NULL DEFAULT now(),
    archived_at timestamptz
);
CREATE TABLE project_members (
    project_id uuid NOT NULL REFERENCES projects(id),
    employee uuid NOT NULL REFERENCES employments(id),
    reports_to uuid,
    status text NOT NULL CHECK (status IN ('invited','active','left')),
    support_until timestamptz,
    invitation uuid UNIQUE REFERENCES employee_plans(id),
    joined_at timestamptz DEFAULT now(),
    PRIMARY KEY (project_id,employee),
    FOREIGN KEY (project_id,reports_to) REFERENCES project_members(project_id,employee),
    CHECK (reports_to <> employee),
    CHECK (reports_to IS NOT NULL OR (support_until IS NULL AND status='active')),
    CHECK (status <> 'invited' OR invitation IS NOT NULL)
);
CREATE UNIQUE INDEX project_one_lead ON project_members(project_id) WHERE reports_to IS NULL;
CREATE INDEX projects_by_employee ON project_members(employee,project_id);
ALTER TABLE projects ADD FOREIGN KEY (id,lead) REFERENCES project_members(project_id,employee) DEFERRABLE INITIALLY DEFERRED;
ALTER TABLE tasks ADD COLUMN project_id uuid REFERENCES projects(id);
CREATE INDEX project_assignments ON tasks(project_id) WHERE project_id IS NOT NULL;

CREATE VIEW active_project_members AS
SELECT m.* FROM project_members m JOIN employments e ON e.id=m.employee
JOIN projects p ON p.id=m.project_id
WHERE p.archived_at IS NULL AND m.status='active' AND e.status='active'
AND (m.support_until IS NULL OR m.support_until>now());

-- Keep company reporting for unregistered, legacy tasks. Support guests are
-- not delegated work and do not occupy mandatory calendar slots.
CREATE FUNCTION task_reports(work_id uuid, supervisor uuid) RETURNS SETOF uuid
LANGUAGE sql STABLE AS $$
    SELECT e.id FROM employments e LEFT JOIN tasks t ON t.id=work_id
    WHERE t.project_id IS NULL AND e.manager_employment_id=supervisor AND e.status='active'
    UNION ALL
    SELECT m.employee FROM active_project_members m JOIN tasks t ON m.project_id=t.project_id
    WHERE t.id=work_id AND m.reports_to=supervisor AND m.support_until IS NULL
$$;

CREATE FUNCTION task_manager(work_id uuid, actor uuid) RETURNS boolean
LANGUAGE sql STABLE AS $$
    SELECT EXISTS(SELECT FROM task_reports(work_id,actor))
        OR EXISTS(SELECT FROM departments WHERE leader_employment_id=actor AND status='active')
        OR EXISTS(SELECT FROM tasks t JOIN projects p ON t.project_id=p.id WHERE t.id=work_id AND p.lead=actor)
$$;

CREATE FUNCTION check_project_assignment() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE parent_project uuid; supervisor uuid;
BEGIN
    IF NEW.parent_id IS NOT NULL THEN
        SELECT project_id,assignee INTO parent_project,supervisor FROM tasks WHERE id=NEW.parent_id;
        IF NEW.project_id IS DISTINCT FROM parent_project THEN
            RAISE EXCEPTION 'project mismatch';
        END IF;
    END IF;
    IF NEW.project_id IS NULL THEN RETURN NEW; END IF;
    IF NOT EXISTS(SELECT FROM projects p WHERE p.id=NEW.project_id AND p.archived_at IS NULL
        AND (NEW.parent_id IS NOT NULL OR p.owner_id=NEW.human_reviewer)
        AND (NEW.brief->'source'->>'id')::uuid=p.id) OR EXISTS(
        SELECT FROM unnest(ARRAY[NEW.candidate,NEW.assignee]) who WHERE who IS NOT NULL AND NOT EXISTS(
            SELECT FROM active_project_members m WHERE m.project_id=NEW.project_id AND m.employee=who
            AND m.support_until IS NULL AND m.reports_to IS NOT DISTINCT FROM supervisor))
    THEN RAISE EXCEPTION 'invalid project assignment'; END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER project_assignment BEFORE INSERT OR UPDATE OF candidate,assignee,project_id,parent_id ON tasks
    FOR EACH ROW EXECUTE FUNCTION check_project_assignment();

-- The same transaction that completes a trained hire brings that appointment
-- onto the requesting team, never onto unrelated projects.
CREATE FUNCTION project_staffed() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE pid uuid; staff uuid;
BEGIN
    SELECT t.project_id,r.employment_id INTO pid,staff FROM tasks t JOIN role_training r ON r.request_id=NEW.id
        WHERE t.id=NEW.related_task_id AND t.assignee=NEW.requester_employment_id AND r.passed_at IS NOT NULL;
    IF pid IS NOT NULL AND staff IS NOT NULL THEN
        INSERT INTO project_members(project_id,employee,reports_to,status)
        VALUES(pid,staff,NEW.requester_employment_id,'active');
        INSERT INTO audit_records(actor_type,action,target_type,target_id,after)
        VALUES('system','project.hired','project',pid,jsonb_build_object('employee',staff,'request',NEW.id));
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER project_staffed AFTER UPDATE OF status ON hiring_requests FOR EACH ROW
    WHEN (NEW.related_task_id IS NOT NULL AND NEW.status='fulfilled' AND OLD.status='pending')
    EXECUTE FUNCTION project_staffed();

CREATE OR REPLACE VIEW autonomous_kickoff AS
SELECT t.id,t.version,t.assignee,e.id AS speaker,j.state,j.progress
FROM current_kickoffs k JOIN tasks t ON t.id=k.task_id
JOIN employments e ON e.status='active' AND e.id=ANY(k.participants)
    AND (e.id=t.assignee OR e.id IN (SELECT task_reports(t.id,t.assignee)))
JOIN employments leader ON leader.id=t.assignee AND leader.status='active'
LEFT JOIN runtime_jobs j ON j.task_id=t.id AND j.task_version=t.version
    AND j.employment_id=e.id AND j.purpose='kickoff'
WHERE k.starts_at<=now() AND now()<k.ends_at;

CREATE OR REPLACE VIEW scoped_runtime_jobs AS
SELECT j.id,j.employment_id,j.prompt,j.meeting_turn,j.progress,j.state,j.queue_position,
       j.steps,j.input_tokens,j.output_tokens,j.updated_at,j.purpose,j.task_id,j.task_version,e.agent_id
FROM runtime_jobs j
JOIN employments e ON e.id=j.employment_id AND e.status='active'
LEFT JOIN tasks t ON t.id=j.task_id AND t.version=j.task_version
LEFT JOIN tasks parent ON parent.id=t.parent_id
LEFT JOIN meetings m ON m.id=j.meeting_id
WHERE (t.project_id IS NULL OR EXISTS(SELECT FROM active_project_members am
    WHERE am.project_id=t.project_id AND am.employee=j.employment_id AND am.support_until IS NULL))
 AND ((j.purpose='meeting' AND (j.meeting_id IS NULL OR
       (NOT m.cancelled AND now() >= m.starts_at AND now() < m.ends_at
        AND EXISTS (SELECT 1 FROM employments h WHERE h.id=m.host AND h.status='active'))))
   OR (j.purpose='kickoff' AND t.autonomous AND t.state='working' AND t.pending_kickoff IS NOT NULL
       AND EXISTS (SELECT 1 FROM employments leader WHERE leader.id=t.assignee AND leader.status='active')
       AND (t.assignee=e.id OR e.id IN (SELECT task_reports(t.id,t.assignee)))
       AND EXISTS (SELECT 1 FROM current_kickoffs k WHERE k.task_id=t.id
                   AND e.id=ANY(k.participants) AND k.starts_at<=now() AND now()<k.ends_at))
   OR (j.purpose='reflect' AND t.state='completed' AND t.assignee=e.id)
   OR (j.purpose='unblock' AND t.autonomous AND t.state='blocked' AND parent.assignee=e.id AND parent.state='working')
   OR (j.purpose='review' AND t.state='submitted' AND parent.assignee=e.id)
   OR (t.assignee=e.id AND t.state='working' AND (
       j.purpose='plan'
       OR (j.purpose='execute' AND t.pending_kickoff IS NULL
           AND NOT EXISTS (SELECT 1 FROM tasks child WHERE child.parent_id=t.id)
           AND NOT task_manager(t.id,e.id))
       OR (j.purpose='integrate' AND t.pending_kickoff IS NULL
           AND EXISTS (SELECT 1 FROM tasks child WHERE child.parent_id=t.id)
           AND NOT EXISTS (SELECT 1 FROM tasks child WHERE child.parent_id=t.id AND child.state<>'completed'))
   ))
   OR (j.purpose='agenda' AND EXISTS (
       SELECT FROM employee_plans a WHERE a.job_id=j.id AND a.employment_id=e.id
         AND a.closed_at IS NULL AND a.task_id IS NOT DISTINCT FROM j.task_id
         AND NOT EXISTS(SELECT FROM project_members i WHERE i.invitation=a.id AND i.support_until<=now())
         AND (a.task_id IS NULL OR (t.assignee=e.id AND t.state IN ('working','blocked')))
   )));

CREATE OR REPLACE VIEW autonomous_actions AS
WITH desired AS (
    SELECT t.id,t.version,
        CASE WHEN t.state IN ('submitted','blocked') THEN p.assignee ELSE COALESCE(t.assignee,t.candidate) END AS actor,
        CASE WHEN t.state='proposed' THEN 'accept'
             WHEN t.state='submitted' THEN 'review'
             WHEN t.state='blocked' THEN 'unblock'
             WHEN EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=t.id) THEN 'integrate'
             WHEN task_manager(t.id,t.assignee)
                THEN 'plan'
             ELSE 'execute' END AS purpose
    FROM tasks t LEFT JOIN tasks p ON p.id=t.parent_id
    WHERE t.autonomous AND (t.pending_kickoff IS NULL OR
        (t.state='working' AND NOT EXISTS (SELECT 1 FROM employments r
          WHERE r.id IN (SELECT task_reports(t.id,t.assignee)) AND r.status='active'))) AND (
        t.state='proposed' OR (t.state IN ('submitted','blocked') AND p.state='working') OR
        (t.state='working' AND t.candidate IS NULL
         AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=t.id AND c.state<>'completed')))
)
SELECT d.id,d.version,d.actor,d.purpose,j.id AS job,j.progress
FROM desired d JOIN employments e ON e.id=d.actor AND e.status='active'
LEFT JOIN scoped_runtime_jobs j ON j.task_id=d.id AND j.task_version=d.version
    AND j.purpose=d.purpose AND j.employment_id=d.actor
WHERE (NOT EXISTS (SELECT FROM tasks t WHERE t.id=d.id AND t.project_id IS NOT NULL) OR EXISTS(SELECT FROM tasks t JOIN active_project_members m ON m.project_id=t.project_id WHERE t.id=d.id AND m.employee=d.actor AND m.support_until IS NULL))
  AND (j.id IS NULL OR (j.state='done' AND d.purpose IN ('execute','integrate','review','unblock')))
  AND (d.purpose NOT IN ('execute','integrate') OR (
      NOT EXISTS (SELECT 1 FROM task_dependencies dep JOIN tasks s ON s.id=dep.prerequisite
                  WHERE dep.task_id=d.id AND s.state<>'completed')
      AND NOT EXISTS (SELECT 1 FROM resolved_inputs r WHERE r.target=d.id AND r.value IS NULL
                      AND (r.required_at='execute' OR d.purpose='integrate'))))
UNION ALL
SELECT id,version,speaker,'kickoff',NULL,NULL FROM autonomous_kickoff WHERE state IS NULL
UNION ALL
SELECT id,version,assignee,'minutes',NULL,string_agg(speaker::text || ' ' || progress, E'\n' ORDER BY speaker)
FROM autonomous_kickoff GROUP BY id,version,assignee HAVING count(*)=count(*) FILTER (WHERE state='done');

CREATE OR REPLACE VIEW staffed_plans AS
SELECT t.id,t.assignee,t.version
FROM tasks t JOIN scoped_runtime_jobs j ON j.task_id=t.id AND j.purpose='plan'
WHERE t.autonomous AND t.pending_kickoff IS NULL AND j.state='waiting'
 AND EXISTS (SELECT 1 FROM hiring_requests h WHERE h.related_task_id=t.id
             AND h.requester_employment_id=t.assignee AND h.status='fulfilled')
 AND NOT EXISTS (SELECT 1 FROM hiring_requests h WHERE h.related_task_id=t.id AND h.status='pending')
 AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=t.id)
 AND EXISTS (SELECT 1 FROM employments r WHERE r.id IN (SELECT task_reports(t.id,t.assignee)) AND r.status='active'
             AND NOT (j.prompt::jsonb->'direct_reports' @> jsonb_build_array(jsonb_build_object('id',r.id))));
