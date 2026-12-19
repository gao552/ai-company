-- Founding vacancies are owned by the human. They need no fictitious employee.
ALTER TABLE hiring_requests ALTER COLUMN requester_employment_id DROP NOT NULL,
  ADD COLUMN owner_id uuid REFERENCES human_principals(id),
  ADD COLUMN lead_department_id uuid REFERENCES departments(id),
  ADD COLUMN candidate_name text,
  ADD CONSTRAINT hiring_origin CHECK (
    (requester_employment_id IS NOT NULL AND owner_id IS NULL AND lead_department_id IS NULL AND candidate_name IS NULL)
    OR (requester_employment_id IS NULL AND owner_id IS NOT NULL AND lead_department_id IS NOT NULL
        AND candidate_name IS NOT NULL AND btrim(candidate_name)<>'' AND related_task_id IS NULL));
CREATE UNIQUE INDEX founding_vacancy ON hiring_requests(lead_department_id)
    WHERE lead_department_id IS NOT NULL AND status='pending';

-- Save the attempt separately from the qualification. Interrupted training is not a pass.
ALTER TABLE role_training ADD COLUMN progress jsonb CHECK (jsonb_typeof(progress)='object');

CREATE FUNCTION check_founding_assignment() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE seat record;
BEGIN
    SELECT h.lead_department_id,h.candidate_name,h.status,d.parent_id INTO seat
      FROM role_training r JOIN hiring_requests h ON h.id=r.request_id
      JOIN departments d ON d.id=h.lead_department_id WHERE r.position_id=NEW.position_id;
    IF NOT FOUND AND NEW.manager_employment_id IS NULL AND EXISTS(
        SELECT FROM hiring_requests h JOIN departments d ON d.id=h.lead_department_id
         WHERE h.status='pending' AND d.parent_id IS NULL) THEN
        RAISE EXCEPTION 'the first director must qualify for the reserved position' USING ERRCODE='23514';
    END IF;
    IF FOUND AND (TG_OP='INSERT' OR OLD.position_id IS DISTINCT FROM NEW.position_id) THEN
        IF seat.status<>'pending' OR NEW.department_id<>seat.lead_department_id
           OR NOT EXISTS(SELECT FROM agents WHERE id=NEW.agent_id AND name=seat.candidate_name)
           OR (seat.parent_id IS NULL AND NEW.manager_employment_id IS NOT NULL)
           OR (seat.parent_id IS NOT NULL AND NOT EXISTS(
                SELECT FROM departments d JOIN employments e ON e.id=d.leader_employment_id
                WHERE d.id=seat.parent_id AND e.status='active' AND e.id=NEW.manager_employment_id)) THEN
            RAISE EXCEPTION 'candidate or reporting relationship does not match the vacancy' USING ERRCODE='23514';
        END IF;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER founding_assignment BEFORE INSERT OR UPDATE OF position_id ON employments
    FOR EACH ROW EXECUTE FUNCTION check_founding_assignment();

-- A different position cannot be substituted as acting head during training.
CREATE FUNCTION check_founding_leader() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS(SELECT FROM hiring_requests h JOIN role_training r ON r.request_id=h.id
          WHERE h.lead_department_id=NEW.id AND h.status='pending'
            AND NOT EXISTS(SELECT FROM employments e WHERE e.id=NEW.leader_employment_id
              AND e.position_id=r.position_id AND e.status='active' AND r.passed_at IS NOT NULL)) THEN
        RAISE EXCEPTION 'leader has not qualified for this vacancy' USING ERRCODE='23514';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER founding_leader BEFORE UPDATE OF leader_employment_id ON departments
    FOR EACH ROW WHEN (NEW.leader_employment_id IS NOT NULL) EXECUTE FUNCTION check_founding_leader();

CREATE VIEW founding_roster AS
SELECT h.id, r.employment_id, e.agent_id, h.lead_department_id AS department_id,
       (h.status='fulfilled' AND r.passed_at IS NOT NULL AND d.status='active'
        AND e.status='active' AND d.leader_employment_id=e.id AND e.position_id=r.position_id
        AND e.department_id=d.id AND e.manager_employment_id IS NOT DISTINCT FROM parent.leader_employment_id) IS TRUE AS ready
FROM hiring_requests h
JOIN departments d ON d.id=h.lead_department_id
LEFT JOIN departments parent ON parent.id=d.parent_id
LEFT JOIN role_training r ON r.request_id=h.id
LEFT JOIN employments e ON e.id=r.employment_id;

CREATE FUNCTION check_founding_roster() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS(SELECT FROM founding_roster WHERE NOT ready) THEN
        RAISE EXCEPTION 'founding leadership incomplete' USING ERRCODE='23514';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER opening_requires_leaders BEFORE INSERT ON runtime_jobs FOR EACH ROW
    WHEN (NEW.purpose='meeting' AND CASE WHEN NEW.prompt IS JSON OBJECT
           THEN NEW.prompt::jsonb ? 'opening' ELSE false END)
    EXECUTE FUNCTION check_founding_roster();
CREATE TRIGGER project_requires_leaders BEFORE INSERT ON tasks FOR EACH ROW
    WHEN (NEW.parent_id IS NULL AND NEW.autonomous) EXECUTE FUNCTION check_founding_roster();
