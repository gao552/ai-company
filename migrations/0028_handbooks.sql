-- No exam answers or training logs are part of an employee's working context.
CREATE VIEW current_handbooks AS
SELECT e.id AS employment_id, jsonb_build_object(
    'purpose',r.handbook->'purpose','concepts',r.handbook->'concepts',
    'standards',(SELECT jsonb_agg(jsonb_build_object(
        'name',s->'name','check',s->'check','good',s->'good','bad',s->'bad','source',s->'source')
        ORDER BY ordinal) FROM jsonb_array_elements(r.handbook->'standards') WITH ORDINALITY AS criteria(s,ordinal))
) AS handbook
FROM employments e JOIN role_training r ON r.employment_id=e.id AND r.position_id=e.position_id
JOIN hiring_requests h ON h.id=r.request_id AND h.status='fulfilled'
WHERE e.status='active' AND r.passed_at IS NOT NULL;
