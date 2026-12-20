-- Existing appointments and handbooks retain their original timestamp.
-- PostgreSQL follows the rename in CHECK constraints, current_handbooks and
-- founding_roster. PL/pgSQL trigger bodies must be updated separately.
ALTER TABLE role_training RENAME COLUMN passed_at TO completed_at;

-- Some installations already support owner-authorized exceptions. Keep
-- those decisions distinct from completion and do not grant new exceptions.
DO $$
BEGIN
    IF EXISTS (SELECT FROM pg_attribute WHERE attrelid='role_training'::regclass
               AND attname='waived_at' AND NOT attisdropped) THEN
        CREATE VIEW onboarding_status AS
        SELECT request_id, position_id, employment_id,
               completed_at IS NOT NULL OR waived_at IS NOT NULL AS ready
        FROM role_training;
    ELSE
        CREATE VIEW onboarding_status AS
        SELECT request_id, position_id, employment_id, completed_at IS NOT NULL AS ready
        FROM role_training;
    END IF;
END $$;

CREATE OR REPLACE FUNCTION require_role_training() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT FROM onboarding_status WHERE position_id=NEW.position_id
               AND (NOT ready OR (employment_id IS NOT NULL AND employment_id<>NEW.id))) THEN
        RAISE EXCEPTION 'position requires completed training' USING ERRCODE='23514';
    END IF;
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION check_founding_leader() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT FROM hiring_requests h JOIN onboarding_status r ON r.request_id=h.id
        WHERE h.lead_department_id=NEW.id AND h.status='pending'
          AND NOT EXISTS (SELECT FROM employments e WHERE e.id=NEW.leader_employment_id
            AND e.position_id=r.position_id AND e.status='active' AND r.ready)) THEN
        RAISE EXCEPTION 'leadership appointment incomplete' USING ERRCODE='23514';
    END IF;
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION project_staffed() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE pid uuid; staff uuid;
BEGIN
    SELECT t.project_id,r.employment_id INTO pid,staff FROM tasks t
        JOIN onboarding_status r ON r.request_id=NEW.id
        WHERE t.id=NEW.related_task_id AND t.assignee=NEW.requester_employment_id AND r.ready;
    IF pid IS NOT NULL AND staff IS NOT NULL THEN
        INSERT INTO project_members(project_id,employee,reports_to,status)
        VALUES(pid,staff,NEW.requester_employment_id,'active');
        INSERT INTO audit_records(actor_type,action,target_type,target_id,after)
        VALUES('system','project.hired','project',pid,jsonb_build_object('employee',staff,'request',NEW.id));
    END IF;
    RETURN NEW;
END $$;
