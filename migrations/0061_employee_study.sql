-- The active window belongs to a job. Its private notebook survives that job.
CREATE TABLE employee_studies (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    agent_id uuid NOT NULL REFERENCES agents(id),
    question text NOT NULL CHECK (char_length(question) BETWEEN 1 AND 1000),
    version bigint NOT NULL DEFAULT 0,
    result jsonb NOT NULL DEFAULT '{}',
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (agent_id,id)
);
ALTER TABLE knowledge_sessions ADD COLUMN study_id uuid REFERENCES employee_studies(id);
ALTER TABLE runtime_jobs ADD COLUMN study_steps integer NOT NULL DEFAULT 0;

CREATE TABLE study_records (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    agent_id uuid NOT NULL,
    study_id uuid NOT NULL,
    ordinal bigint NOT NULL,
    kind text NOT NULL CHECK (kind IN ('discover','note','practice','search','fetch')),
    title text NOT NULL,
    parent uuid,
    receipt jsonb NOT NULL,
    snapshot jsonb,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (agent_id,id),
    UNIQUE (study_id,id),
    UNIQUE (study_id,ordinal),
    FOREIGN KEY (agent_id,study_id) REFERENCES employee_studies(agent_id,id),
    FOREIGN KEY (study_id,parent) REFERENCES study_records(study_id,id)
);

-- Search hits and attempted actions stay in the private catalog. A citation
-- requires a page actually read or an operation with a real snapshot.
CREATE VIEW study_evidence AS
SELECT agent_id,id,study_id,kind,ordinal,title FROM study_records
WHERE (kind='fetch' AND receipt#>>'{result,text}' IS NOT NULL)
   OR (kind='practice' AND snapshot IS NOT NULL);

-- Study observations have their own provenance, independent of hiring and delivery.
ALTER TABLE knowledge_evidence
    DROP CONSTRAINT knowledge_evidence_check,
    DROP COLUMN record_id,
    ADD COLUMN study_record uuid,
    ADD FOREIGN KEY (agent_id,study_record) REFERENCES study_records(agent_id,id);
ALTER TABLE knowledge_evidence
    ADD CHECK (num_nonnulls(training_id,event_id,inspection_id,verification_id,study_record)=1),
    ADD COLUMN record_id uuid GENERATED ALWAYS AS
        (coalesce(training_id,event_id,inspection_id,verification_id,study_record)) STORED,
    ADD PRIMARY KEY (agent_id,revision,record_id);
