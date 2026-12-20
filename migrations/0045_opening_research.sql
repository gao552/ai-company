-- Independent preparation shares the consultation scheduler, never the reply channel.
ALTER TABLE employee_plans
    ADD COLUMN premeeting boolean NOT NULL DEFAULT false,
    ADD COLUMN research_web boolean NOT NULL DEFAULT false,
    ADD COLUMN reading_step bigint,
    ADD COLUMN delay_reason text,
    ADD COLUMN delay_granted boolean NOT NULL DEFAULT false,
    ADD CONSTRAINT private_preparation CHECK (
        (premeeting AND consultation IS NOT NULL AND support_origin IS NULL
         AND NOT allow_sharing AND response IS NULL)
        OR (NOT premeeting AND NOT research_web AND delay_reason IS NULL AND NOT delay_granted));
CREATE UNIQUE INDEX one_opening_preparation ON employee_plans(consultation, employment_id)
    WHERE premeeting;

-- Keep readings separate from the employee's short working note. The owner
-- sees only the status, an explicit request for more time and usage totals.
CREATE TABLE preparation_readings (
    plan_id uuid NOT NULL REFERENCES employee_plans(id),
    step bigint NOT NULL CHECK (step>0),
    reading jsonb NOT NULL,
    PRIMARY KEY (plan_id,step)
);

CREATE VIEW opening_turns AS
SELECT j.id, j.employment_id, j.state, j.prompt::jsonb->>'opening' AS project,
       j.prompt::jsonb->>'summarize'='true' AS chair
FROM runtime_jobs j
WHERE j.purpose='meeting' AND j.meeting_id IS NULL AND
      CASE WHEN j.prompt IS JSON OBJECT THEN j.prompt::jsonb ? 'opening' ELSE false END;

-- Recheck personal memory ownership and status on every read, including revisits.
CREATE VIEW preparation_context AS
SELECT p.id, jsonb_build_object(
    'note',p.note, 'web',p.research_web,'delay_granted',p.delay_granted,
    'meeting_started',EXISTS(SELECT FROM opening_turns o WHERE o.project=p.consultation::text),
    -- Restrict the first chair's public summary to that round's speakers.
    -- Check attendance after selecting the round so a later meeting cannot substitute for it.
    'meeting_summary',(SELECT first_round.progress FROM (
        SELECT j.employment_id,j.prompt::jsonb->'prior_jobs' AS speakers,j.progress
        FROM opening_turns o JOIN runtime_jobs j ON o.id=j.id
        JOIN projects pr ON pr.id=p.consultation AND pr.lead=j.employment_id
        WHERE o.project=p.consultation::text AND o.chair AND o.state='done'
        ORDER BY j.updated_at,j.id LIMIT 1
    ) first_round WHERE first_round.employment_id=e.id OR EXISTS(
        SELECT FROM opening_turns speaker WHERE speaker.project=p.consultation::text
          AND speaker.employment_id=e.id AND speaker.state='done' AND first_round.speakers ? speaker.id::text)),
    'sources',ARRAY(SELECT step FROM preparation_readings WHERE plan_id=p.id ORDER BY step DESC LIMIT 16),
    'reading',CASE WHEN p.reading_step IS NULL THEN NULL
       WHEN r.step IS NULL THEN jsonb_build_object('error','没有该步的资料')
       WHEN r.reading ? 'memory_query' THEN jsonb_build_object(
          'query',r.reading->'memory_query',
          'matches',coalesce((SELECT jsonb_agg(to_jsonb(hit)) FROM (
              SELECT m.layer, m.entry_key, left(m.content,800) AS excerpt, m.version
              FROM memory_entries m
              WHERE m.agent_id=e.agent_id AND m.status='active'
                AND strpos(lower(m.entry_key||' '||m.content),lower(r.reading->>'memory_query'))>0
              ORDER BY m.created_at DESC,m.id LIMIT 5
          ) hit),'[]'::jsonb))
       ELSE r.reading END
) AS context
FROM employee_plans p JOIN employments e ON e.id=p.employment_id AND e.status='active'
LEFT JOIN preparation_readings r ON r.plan_id=p.id AND r.step=p.reading_step
WHERE p.premeeting AND p.closed_at IS NULL;
