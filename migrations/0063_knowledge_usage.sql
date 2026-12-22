-- Use belongs to the exact revision seen by the employee.
CREATE TABLE knowledge_usage (
    agent_id uuid NOT NULL,
    revision uuid NOT NULL,
    usage_count bigint NOT NULL DEFAULT 1 CHECK (usage_count > 0),
    last_usage timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (agent_id,revision),
    FOREIGN KEY (agent_id,revision) REFERENCES memory_entries(agent_id,id)
);
