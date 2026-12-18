-- A qualification belongs to one appointment in one position, never the entire team.
CREATE TABLE role_training (
    request_id uuid PRIMARY KEY REFERENCES hiring_requests(id),
    position_id uuid NOT NULL UNIQUE REFERENCES positions(id),
    employment_id uuid UNIQUE REFERENCES employments(id),
    handbook jsonb CHECK (jsonb_typeof(handbook)='object'
        AND handbook ? 'standards' AND jsonb_typeof(handbook->'standards')='array'
        AND jsonb_array_length(handbook->'standards') BETWEEN 3 AND 5),
    enrolled_at timestamptz NOT NULL DEFAULT now(),
    passed_at timestamptz,
    CHECK ((passed_at IS NULL) = (handbook IS NULL)),
    CHECK (employment_id IS NULL OR passed_at IS NOT NULL)
);

-- Only positions reserved for trainees are gated. A trainee has no active seat
-- and cannot appear in rosters, meeting bookings or execution queues.
CREATE FUNCTION require_role_training() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM role_training WHERE position_id=NEW.position_id
               AND (passed_at IS NULL OR (employment_id IS NOT NULL AND employment_id<>NEW.id))) THEN
        RAISE EXCEPTION 'position requires completed training' USING ERRCODE='23514';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER role_admission BEFORE INSERT OR UPDATE OF position_id ON employments
FOR EACH ROW EXECUTE FUNCTION require_role_training();
