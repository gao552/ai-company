ALTER TABLE runtime_jobs
    DROP COLUMN knowledge_result,
    ADD COLUMN knowledge_takeaway text CHECK (char_length(knowledge_takeaway) <= 800);

CREATE TABLE knowledge_sessions (
    job_id uuid PRIMARY KEY REFERENCES runtime_jobs(id) ON DELETE CASCADE,
    question text NOT NULL CHECK (char_length(question) BETWEEN 1 AND 1000),
    result jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(result) = 'object')
);
