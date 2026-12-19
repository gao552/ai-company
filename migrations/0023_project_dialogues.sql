-- The initiating job owns the private checkpoint. Only explicit speech crosses seats.
CREATE TABLE project_dialogues (
    id uuid PRIMARY KEY REFERENCES meetings(id),
    origin uuid NOT NULL REFERENCES runtime_jobs(id),
    scope_task uuid NOT NULL REFERENCES tasks(id),
    blocking boolean NOT NULL,
    round_no integer NOT NULL DEFAULT 0 CHECK (round_no >= 0),
    conclusion text,
    has_minutes boolean NOT NULL DEFAULT false,
    closed_at timestamptz,
    CHECK ((conclusion IS NULL)=(closed_at IS NULL)),
    CHECK (NOT has_minutes OR (closed_at IS NOT NULL AND round_no>0))
);
CREATE UNIQUE INDEX dialogue_in_progress ON project_dialogues(origin) WHERE blocking AND closed_at IS NULL;
CREATE INDEX project_meeting_outcomes ON project_dialogues(scope_task,closed_at);

-- Only decisions from this project and this exact employment may follow a
-- participant into another stage. A new appointment has a different id.
CREATE VIEW project_tasks AS
WITH RECURSIVE tree(task_id,root_id) AS (
    SELECT id,id FROM tasks WHERE parent_id IS NULL AND autonomous
    UNION ALL
    SELECT t.id,p.root_id FROM tree p JOIN tasks t ON t.parent_id=p.task_id AND t.autonomous
)
SELECT * FROM tree;

ALTER TABLE runtime_jobs ADD COLUMN dialogue_round integer CHECK (dialogue_round IS NULL OR
    (dialogue_round >= 0 AND purpose='meeting' AND meeting_id IS NOT NULL));
DROP INDEX meeting_turn_once;
CREATE UNIQUE INDEX meeting_turn_once ON runtime_jobs(meeting_id,employment_id,coalesce(dialogue_round,-1))
    WHERE meeting_id IS NOT NULL;

-- The original pass over earlier seats applies only to ordinary calendar bookings.
-- Dialogue seats are queued one at a time with their own ordered history.
CREATE OR REPLACE VIEW ready_runtime_jobs AS
WITH prior AS (
    -- The owner submits each round in roster order. Only statements from this opening may be shared.
    SELECT j.id,x.ordinal,a.name,p.progress,p.state
    FROM runtime_jobs j
    CROSS JOIN LATERAL jsonb_array_elements_text(
        CASE WHEN j.purpose='meeting' AND j.prompt IS JSON OBJECT THEN j.prompt::jsonb->'prior_jobs' END
    ) WITH ORDINALITY x(job,ordinal)
    LEFT JOIN runtime_jobs p ON p.id=x.job::uuid AND p.purpose='meeting'
        AND CASE WHEN p.prompt IS JSON OBJECT AND j.prompt IS JSON OBJECT
                 THEN p.prompt::jsonb->>'opening'=j.prompt::jsonb->>'opening' END
    LEFT JOIN employments e ON e.id=p.employment_id LEFT JOIN agents a ON a.id=e.agent_id
    WHERE j.state='ready'
    UNION ALL
    SELECT j.id,p.ordinal,p.name,p.progress,p.state
    FROM runtime_jobs j JOIN kickoff_speakers me ON me.id=j.task_id AND me.version=j.task_version
        AND me.speaker=j.employment_id
    JOIN kickoff_speakers p ON p.id=me.id AND p.ordinal<me.ordinal
    WHERE j.purpose='kickoff' AND j.state='ready'
    UNION ALL
    SELECT j.id,array_position(m.accepted,p.employment_id),a.name,p.progress,p.state
    FROM runtime_jobs j JOIN meetings m ON m.id=j.meeting_id
    JOIN scoped_runtime_jobs p ON p.id IN (SELECT id FROM runtime_jobs WHERE meeting_id=m.id)
    JOIN agents a ON a.id=p.agent_id
    WHERE j.state='ready' AND j.dialogue_round IS NULL AND array_position(m.accepted,p.employment_id)<array_position(m.accepted,j.employment_id)
), history AS (
    SELECT id,count(*)=count(*) FILTER (WHERE state='done') AS complete,
           jsonb_agg(jsonb_build_object('speaker',name,'speech',progress) ORDER BY ordinal) AS speeches
    FROM prior GROUP BY id
)
SELECT j.*,CASE WHEN h.id IS NULL THEN j.prompt
    ELSE (j.prompt::jsonb || jsonb_build_object('speeches',h.speeches))::text END AS assignment
FROM scoped_runtime_jobs j LEFT JOIN history h ON h.id=j.id
WHERE j.state='ready' AND (h.id IS NULL OR h.complete)
 AND NOT EXISTS (SELECT FROM project_dialogues d WHERE d.origin=j.id AND d.blocking AND d.closed_at IS NULL)
 AND NOT EXISTS (
   SELECT FROM project_dialogues d JOIN meetings m ON m.id=d.id
   WHERE d.closed_at IS NULL AND m.starts_at<=now() AND now()<m.ends_at
     AND j.employment_id=ANY(m.participants) AND j.purpose<>'meeting'
 );
