-- Include seats without a job yet: a scheduler tick can enqueue participants one at a time.
CREATE VIEW kickoff_speakers AS
SELECT k.*,array_position(m.participants,k.speaker) AS ordinal,a.name
FROM autonomous_kickoff k JOIN current_kickoffs m ON m.task_id=k.id
JOIN employments e ON e.id=k.speaker JOIN agents a ON a.id=e.agent_id;

CREATE VIEW ready_runtime_jobs AS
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
    WHERE j.state='ready' AND array_position(m.accepted,p.employment_id)<array_position(m.accepted,j.employment_id)
), history AS (
    SELECT id,count(*)=count(*) FILTER (WHERE state='done') AS complete,
           jsonb_agg(jsonb_build_object('speaker',name,'speech',progress) ORDER BY ordinal) AS speeches
    FROM prior GROUP BY id
)
SELECT j.*,CASE WHEN h.id IS NULL THEN j.prompt
    ELSE (j.prompt::jsonb || jsonb_build_object('speeches',h.speeches))::text END AS assignment
FROM scoped_runtime_jobs j LEFT JOIN history h ON h.id=j.id
WHERE j.state='ready' AND (h.id IS NULL OR h.complete);
