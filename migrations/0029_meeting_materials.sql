-- Shared by reference. An invitation alone is not a read grant.
CREATE TABLE meeting_materials (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    owner_id uuid REFERENCES human_principals(id),
    author uuid REFERENCES employments(id),
    name text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 220),
    kind text NOT NULL CHECK (kind IN ('text','document','image','video','audio','file')),
    content bytea NOT NULL CHECK (octet_length(content) BETWEEN 1 AND 67108864),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    excerpt text NOT NULL CHECK (char_length(excerpt)<=16000),
    previews jsonb NOT NULL CHECK (jsonb_typeof(previews)='array' AND jsonb_array_length(previews)<=12),
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK (num_nonnulls(owner_id,author)=1)
);
CREATE INDEX authored_materials ON meeting_materials(author,created_at DESC);

-- Only the final response to a consultation is visible to its requester.
ALTER TABLE employee_plans
    ADD COLUMN consultation uuid,
    ADD COLUMN response text,
    ADD COLUMN allow_sharing boolean NOT NULL DEFAULT false,
    ADD CHECK (consultation IS NULL OR (task_id IS NULL AND automatic AND pattern_id IS NULL)),
    ADD CHECK (response IS NULL OR (consultation IS NOT NULL AND outcome='done' AND closed_at IS NOT NULL)),
    ADD CHECK (NOT allow_sharing OR consultation IS NOT NULL);
CREATE INDEX consultation_by_source ON employee_plans(consultation) WHERE consultation IS NOT NULL;

CREATE TABLE material_shares (
    material_id uuid NOT NULL REFERENCES meeting_materials(id),
    meeting_id uuid REFERENCES meetings(id),
    opening_job uuid REFERENCES runtime_jobs(id),
    plan_id uuid REFERENCES employee_plans(id),
    UNIQUE(plan_id,material_id), UNIQUE(plan_id,ordinal),
    ordinal smallint NOT NULL CHECK (ordinal BETWEEN 1 AND 8),
    CHECK (num_nonnulls(meeting_id,opening_job,plan_id)=1),
    UNIQUE(meeting_id,material_id), UNIQUE(opening_job,material_id),
    UNIQUE(meeting_id,ordinal), UNIQUE(opening_job,ordinal)
);

CREATE VIEW material_readers AS
    SELECT id AS material_id,author AS employment_id FROM meeting_materials WHERE author IS NOT NULL
    UNION ALL
    SELECT l.material_id,j.employment_id FROM material_shares l JOIN runtime_jobs j ON j.id=l.opening_job
    UNION ALL
    SELECT l.material_id,p.employment_id FROM material_shares l JOIN employee_plans p ON p.id=l.plan_id
    UNION ALL
    SELECT l.material_id,unnest(m.accepted) FROM material_shares l JOIN meetings m ON m.id=l.meeting_id
        WHERE NOT m.cancelled;

-- Only the authorized speaking or consultation job gets visual data. Other jobs
-- cannot inherit it by mentioning an attachment ID in a prompt.
CREATE VIEW job_materials AS
    SELECT j.id AS job_id,l.material_id,l.ordinal FROM material_shares l
        JOIN runtime_jobs j ON j.id=l.opening_job AND j.purpose='meeting'
    UNION ALL
    SELECT p.job_id,l.material_id,l.ordinal FROM material_shares l
        JOIN employee_plans p ON p.id=l.plan_id AND p.consultation IS NOT NULL AND p.closed_at IS NULL
    UNION ALL
    SELECT j.id,l.material_id,l.ordinal FROM material_shares l
        JOIN meetings m ON m.id=l.meeting_id AND NOT m.cancelled
        JOIN runtime_jobs j ON j.meeting_id=m.id AND j.purpose='meeting'
        WHERE j.employment_id=ANY(m.accepted) AND j.dialogue_round IS DISTINCT FROM 0
    UNION ALL
    SELECT j.id,l.material_id,l.ordinal FROM material_shares l
        JOIN current_kickoffs m ON m.id=l.meeting_id
        JOIN runtime_jobs j ON j.task_id=m.task_id AND j.task_version=m.task_version AND j.purpose='kickoff'
        WHERE j.employment_id=ANY(m.accepted);
