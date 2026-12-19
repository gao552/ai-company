-- Keep the requesting department stable across transfers and project changes.
ALTER TABLE hiring_requests
    ADD COLUMN responsibilities text CHECK (btrim(responsibilities)<>''),
    ADD COLUMN requesting_department_id uuid REFERENCES departments(id),
    ADD COLUMN origin text NOT NULL DEFAULT 'employee'
        CHECK (origin IN ('employee','founding','concept','daily','task'));
UPDATE hiring_requests h SET requesting_department_id=e.department_id,
    origin=CASE WHEN related_task_id IS NULL THEN 'employee' ELSE 'task' END
    FROM employments e WHERE e.id=h.requester_employment_id;
UPDATE hiring_requests SET origin='founding' WHERE owner_id IS NOT NULL;
ALTER TABLE hiring_requests ADD CHECK (origin NOT IN ('concept','daily')
    OR (responsibilities IS NOT NULL AND requesting_department_id IS NOT NULL AND related_task_id IS NULL));

-- The same scope is read when offering the action and when committing it.
CREATE VIEW recruitment_scope AS
SELECT j.id AS job, e.id AS requester, e.agent_id, e.department_id,
    CASE WHEN j.purpose='meeting' OR a.consultation IS NOT NULL THEN 'concept' ELSE 'daily' END AS origin
FROM runtime_jobs j
JOIN employments e ON e.id=j.employment_id AND e.status='active'
JOIN departments d ON d.id=e.department_id AND d.status='active'
LEFT JOIN employee_plans a ON a.job_id=j.id AND a.employment_id=e.id
WHERE ((j.purpose='meeting' AND j.meeting_id IS NULL
        AND CASE WHEN j.prompt IS JSON OBJECT THEN j.prompt::jsonb ? 'opening' ELSE false END)
    OR (j.purpose='agenda' AND a.id IS NOT NULL AND a.closed_at IS NULL AND a.support_origin IS NULL
        AND NOT EXISTS(SELECT FROM project_members m WHERE m.invitation=a.id)))
AND (d.leader_employment_id=e.id OR e.manager_employment_id IS NULL
    OR EXISTS(SELECT FROM active_project_members m WHERE m.employee=e.id AND m.reports_to IS NULL
        AND m.project_id::text=coalesce(a.consultation::text,
            CASE WHEN j.prompt IS JSON OBJECT THEN j.prompt::jsonb->>'opening' END)));

-- A reserved appointment cannot follow its requester to a different department.
CREATE FUNCTION check_recruited_assignment() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP='UPDATE' AND OLD.position_id=NEW.position_id THEN RETURN NEW; END IF;
    IF EXISTS(SELECT FROM role_training r JOIN hiring_requests h ON h.id=r.request_id
        WHERE r.position_id=NEW.position_id AND h.requester_employment_id IS NOT NULL
          AND (h.status<>'pending' OR h.requesting_department_id IS DISTINCT FROM NEW.department_id
            OR h.requester_employment_id IS DISTINCT FROM NEW.manager_employment_id
            OR NOT EXISTS(SELECT FROM employments e WHERE e.id=h.requester_employment_id
                AND e.status='active' AND e.department_id=NEW.department_id))) THEN
        RAISE EXCEPTION 'vacancy department or manager changed' USING ERRCODE='23514';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER recruited_assignment BEFORE INSERT OR UPDATE OF position_id ON employments
    FOR EACH ROW EXECUTE FUNCTION check_recruited_assignment();
