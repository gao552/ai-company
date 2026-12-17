-- The submission event owns this immutable copy, independent of later drafts.
CREATE TABLE task_submissions (
    task_id uuid NOT NULL,
    version integer NOT NULL,
    outputs jsonb NOT NULL CHECK (jsonb_typeof(outputs)='object'),
    sha256 text NOT NULL,
    PRIMARY KEY(task_id,version),
    FOREIGN KEY(task_id,version) REFERENCES task_events(task_id,version)
);
CREATE VIEW latest_submission AS
    SELECT DISTINCT ON(task_id) * FROM task_submissions ORDER BY task_id,version DESC;

CREATE TABLE task_bindings (
    target uuid NOT NULL REFERENCES tasks(id),
    input_name text NOT NULL,
    source uuid NOT NULL REFERENCES tasks(id),
    output_name text NOT NULL,
    kind text NOT NULL CHECK(kind IN ('integer','text')),
    required_at text NOT NULL CHECK(required_at IN ('execute','integrate')),
    PRIMARY KEY(target,input_name),
    CHECK (target<>source)
);
CREATE INDEX task_bindings_source ON task_bindings(source);
CREATE VIEW resolved_inputs AS
    SELECT b.*,CASE WHEN t.state='completed' THEN s.outputs->b.output_name END AS value
    FROM task_bindings b JOIN tasks t ON t.id=b.source
    LEFT JOIN latest_submission s ON s.task_id=t.id;

CREATE TABLE workspace_files (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    agent_id uuid REFERENCES agents(id),
    department_id uuid REFERENCES departments(id),
    shared_department uuid REFERENCES departments(id),
    audience text NOT NULL CHECK (audience IN ('private','department','company')),
    name text NOT NULL CHECK (btrim(name)<>''),
    content text NOT NULL,
    version integer NOT NULL DEFAULT 1 CHECK(version>0),
    CHECK(num_nonnulls(agent_id,department_id)=1),
    CHECK((audience='department')=(shared_department IS NOT NULL)),
    CHECK(audience<>'private' OR agent_id IS NOT NULL)
);
