-- A recurring obligation is shared by a position. Optional initiative belongs
-- to a person. Neither changes reporting, permissions, or project ownership.
CREATE TABLE work_patterns (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    position_id uuid UNIQUE REFERENCES positions(id),
    agent_id uuid UNIQUE REFERENCES agents(id),
    description text NOT NULL,
    cadence text NOT NULL CHECK (cadence IN ('off','daily','workdays','weekly')),
    local_time time NOT NULL,
    automatic boolean NOT NULL,
    version integer NOT NULL DEFAULT 1 CHECK (version>0),
    CHECK (num_nonnulls(position_id,agent_id)=1),
    CHECK (position_id IS NULL OR cadence='off' OR btrim(description)<>'')
);

ALTER TABLE employee_plans DROP CONSTRAINT employee_plans_outcome_check;
ALTER TABLE employee_plans ADD CONSTRAINT employee_plans_outcome_check
    CHECK (outcome IN ('done','idle','cancelled','obsolete'));
ALTER TABLE employee_plans ADD COLUMN pattern_id uuid REFERENCES work_patterns(id),
    ADD COLUMN plan_day date,
    ADD CHECK ((pattern_id IS NULL)=(plan_day IS NULL));

-- Replacing a pending reminder can change its time or mode on the same
-- day. Completed and deliberately skipped slots still count for that day.
CREATE UNIQUE INDEX employee_plan_occurrence ON employee_plans(employment_id,pattern_id,plan_day)
    WHERE pattern_id IS NOT NULL AND outcome IS DISTINCT FROM 'obsolete';

CREATE VIEW employee_work_profiles AS
SELECT e.id AS employment_id, jsonb_build_object(
    'agent_id',a.id,'employment_id',e.id,'name',a.name,'personality',a.personality,
    'position_id',p.id,'position',p.title,'department',dept.name,'responsibilities',p.responsibilities,
    'manager',e.manager_employment_id,'department_leader',coalesce(dept.leader_employment_id=e.id,false),
    'direct_reports',(SELECT count(*) FROM employments r WHERE r.manager_employment_id=e.id AND r.status='active'),
    'duty',jsonb_build_object('description',coalesce(d.description,''),'cadence',coalesce(d.cadence,'off'),
        'local_time',coalesce(to_char(d.local_time,'HH24:MI'),'09:00'),'automatic',coalesce(d.automatic,false),'version',coalesce(d.version,0)),
    'initiative',jsonb_build_object('description',coalesce(i.description,''),'cadence',coalesce(i.cadence,'off'),
        'local_time',coalesce(to_char(i.local_time,'HH24:MI'),'15:00'),'automatic',coalesce(i.automatic,false),'version',coalesce(i.version,0))
) AS profile
FROM employments e JOIN agents a ON a.id=e.agent_id JOIN departments dept ON dept.id=e.department_id
JOIN positions p ON p.id=e.position_id
LEFT JOIN work_patterns d ON d.position_id=e.position_id
LEFT JOIN work_patterns i ON i.agent_id=e.agent_id
WHERE e.status='active';

-- Reassignment must revoke queued duty sessions before the next dispatch,
-- even during the interval between two scheduler ticks.
CREATE FUNCTION retire_old_duties() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE employee_plans a SET closed_at=now(),outcome='obsolete'
    FROM work_patterns w WHERE a.pattern_id=w.id AND a.employment_id=NEW.id
      AND a.closed_at IS NULL AND w.position_id=OLD.position_id;
    RETURN NEW;
END $$;
CREATE TRIGGER retire_old_duties AFTER UPDATE OF position_id ON employments
FOR EACH ROW WHEN (OLD.position_id IS DISTINCT FROM NEW.position_id) EXECUTE FUNCTION retire_old_duties();
