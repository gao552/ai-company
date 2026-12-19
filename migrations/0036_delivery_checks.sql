-- Observations are append-only and always identify one immutable submission.
CREATE TABLE delivery_checks (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    task_id uuid NOT NULL,
    version integer NOT NULL,
    employee uuid REFERENCES employments(id),
    owner_id uuid REFERENCES human_principals(id),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    report jsonb NOT NULL CHECK (jsonb_typeof(report)='object'
        AND report->>'outcome' IN ('passed','failed','inconclusive')),
    CHECK (num_nonnulls(employee,owner_id)=1),
    FOREIGN KEY (task_id,version) REFERENCES task_submissions(task_id,version)
);
CREATE INDEX delivery_checks_version ON delivery_checks(task_id,version,recorded_at);
CREATE FUNCTION submission_checks(work uuid, revision integer) RETURNS jsonb
LANGUAGE sql STABLE AS $$
    SELECT coalesce(jsonb_agg(report || jsonb_build_object('id',id,'employee',employee,
        'recorded_at',recorded_at) ORDER BY recorded_at,id),'[]')
    FROM delivery_checks WHERE task_id=work AND version=revision
$$;
