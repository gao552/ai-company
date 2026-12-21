-- A vector is reusable only for identical text belonging to the same person.
-- Visibility, version and evidence identifiers always come from the live sources.
CREATE TABLE semantic_vectors (
    agent_id uuid NOT NULL REFERENCES agents(id),
    fingerprint bytea NOT NULL,
    model text NOT NULL,
    embedding real[] NOT NULL CHECK (cardinality(embedding) > 0),
    PRIMARY KEY (agent_id, fingerprint)
);

CREATE FUNCTION personal_semantic_chunks(who uuid)
RETURNS TABLE (source text, source_id uuid, part int, body text, fingerprint bytea, item jsonb)
LANGUAGE sql STABLE AS $$
    WITH documents AS (
        SELECT 'knowledge' AS origin, e.id,
            concat_ws(E'\n',e.title,nullif(e.content,e.title)) AS content,
            jsonb_build_object('id',e.entry_key,'version',e.version,'title',left(e.title,160),
                'kind',e.layer,'created_at',e.created_at) AS metadata
        FROM memory_entries e
        WHERE e.agent_id=who AND e.title IS NOT NULL AND e.status='active'
        UNION ALL
        SELECT 'training',r.id,
            concat_ws(E'\n',r.title,r.metadata->>'summary',r.metadata->>'conclusion',
                r.metadata->>'tool',r.metadata->'approach'->>'method',
                CASE WHEN r.kind IN ('material','practice') THEN (
                    SELECT string_agg(g.metadata->>'conclusion',E'\n' ORDER BY g.ordinal)
                    FROM training_records g
                    WHERE g.agent_id=who AND g.request_id=r.request_id AND g.kind='goal'
                    AND g.metadata->(CASE r.kind WHEN 'material' THEN 'sources' ELSE 'practices' END)
                        @> jsonb_build_array(r.ordinal)
                ) END),
            jsonb_build_object('record',r.id,'kind',r.kind,'request',r.request_id,
                'ordinal',r.ordinal,'title',left(r.title,160))
        FROM training_records r WHERE r.agent_id=who AND r.kind<>'revision'
        UNION ALL
        SELECT 'work',w.id,
            concat_ws(E'\n',w.title,w.criteria,w.question,w.feedback,
                w.report->>'method',w.report->>'outcome',w.report->>'evidence',w.delivery),
            jsonb_strip_nulls(jsonb_build_object('record',w.id,'kind',w.kind,'title',left(w.title,160),
                'task_id',w.task_id,'task_version',w.task_version,'occurred_at',w.occurred_at,
                'submission_version',w.submission_version,'preview_version',w.preview_version))
        FROM personal_work(who) w
    )
    SELECT d.origin,d.id,p.start_at,c.fragment,sha256(convert_to(c.fragment,'UTF8')),d.metadata
    FROM documents d
    CROSS JOIN LATERAL generate_series(1,greatest(length(d.content)-32,1),352) p(start_at)
    CROSS JOIN LATERAL (SELECT substr(d.content,p.start_at,384) AS fragment) c
    WHERE btrim(c.fragment)<>''
$$;
