-- For topics and knowledge, entry_key is the UUID of revision 1.
-- Titles can change or coincide without changing the identity of a node.
ALTER TABLE memory_entries DROP CONSTRAINT memory_entries_layer_check,
    ADD COLUMN title text,
    ADD CHECK (layer IN ('experience','atom','scene','profile','work','topic','knowledge')),
    ADD CHECK ((layer IN ('topic','knowledge')) = (title IS NOT NULL)),
    ADD CHECK (title IS NULL OR (btrim(title) <> '' AND (version > 1 OR entry_key=id::text)));

CREATE TABLE knowledge_links (
    agent_id uuid NOT NULL,
    source uuid NOT NULL,
    target uuid NOT NULL,
    relation text NOT NULL CHECK (relation IN ('contains','related','supports','contradicts')),
    description text NOT NULL DEFAULT '',
    PRIMARY KEY (agent_id,source,target,relation),
    CHECK (source<>target),
    FOREIGN KEY (agent_id,source) REFERENCES memory_entries(agent_id,id),
    FOREIGN KEY (agent_id,target) REFERENCES memory_entries(agent_id,id)
);
CREATE INDEX knowledge_incoming ON knowledge_links(agent_id,target);

ALTER TABLE role_training ADD COLUMN knowledge_imported_at timestamptz;
CREATE TABLE training_records (
    agent_id uuid NOT NULL REFERENCES agents(id),
    id uuid NOT NULL,
    request_id uuid NOT NULL REFERENCES role_training(request_id),
    kind text NOT NULL CHECK (kind IN ('goal','revision','material','practice','handbook')),
    ordinal integer NOT NULL,
    title text NOT NULL,
    metadata jsonb NOT NULL,
    PRIMARY KEY (agent_id,id),
    UNIQUE (request_id,kind,ordinal)
);

CREATE TABLE knowledge_evidence (
    agent_id uuid NOT NULL,
    revision uuid NOT NULL,
    record_id uuid NOT NULL,
    PRIMARY KEY (agent_id,revision,record_id),
    FOREIGN KEY (agent_id,revision) REFERENCES memory_entries(agent_id,id),
    FOREIGN KEY (agent_id,record_id) REFERENCES training_records(agent_id,id)
);

-- A private result is available only on the next turn of this job.
ALTER TABLE runtime_jobs ADD COLUMN knowledge_result jsonb;
