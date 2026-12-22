-- A derived, private index. No original memory or evidence is retired here.
CREATE TABLE personal_memory_indexes (
    agent_id uuid PRIMARY KEY REFERENCES agents(id),
    indexed_keys uuid[] NOT NULL DEFAULT '{}',
    entries jsonb CHECK (jsonb_typeof(entries)='array'),
    claim uuid,
    claim_until timestamptz
);

-- Use the same selection for consolidation and for checking references at
-- dispatch. Reading the index itself must never increase a usage counter.
CREATE FUNCTION memory_index_candidates(who uuid, details boolean)
RETURNS jsonb[] LANGUAGE sql STABLE AS $$
    SELECT ARRAY(
        SELECT jsonb_build_object('key',m.id,'id',m.entry_key,'version',m.version,
            'kind',m.layer,'title',left(m.title,80),
            'excerpt',CASE WHEN details THEN left(m.content,240) END)
        FROM memory_entries m LEFT JOIN knowledge_usage u
            ON u.agent_id=m.agent_id AND u.revision=m.id
        WHERE m.agent_id=who AND m.title IS NOT NULL AND m.status='active'
          AND coalesce(u.last_usage,m.created_at)>=now()-interval '90 days'
        ORDER BY u.usage_count DESC NULLS LAST,coalesce(u.last_usage,m.created_at) DESC,m.id
        LIMIT 24
    ) || CASE WHEN details OR EXISTS (
        SELECT FROM personal_memory_indexes WHERE agent_id=who AND entries IS NOT NULL
    ) THEN ARRAY(
        SELECT jsonb_build_object('key',w.id,'record',w.id,'kind',w.kind,
            'title',CASE WHEN details THEN left(w.title,80) END,
            'excerpt',CASE WHEN details THEN left(CASE WHEN w.kind='verification'
                THEN concat_ws(' ',w.report->>'outcome',w.report->>'method',w.report->>'evidence')
                ELSE w.feedback END,240) END)
        FROM personal_work(who) w
        WHERE w.kind IN ('return','iterate','approve','inspection','verification')
          AND w.occurred_at>=now()-interval '90 days'
        ORDER BY w.occurred_at DESC,w.id LIMIT 8
    ) ELSE '{}'::jsonb[] END
$$;
