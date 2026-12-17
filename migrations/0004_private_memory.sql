-- A logical entry is identified by owner, layer and key. Sources point to exact revisions.
CREATE TABLE memory_entries (
    agent_id uuid NOT NULL REFERENCES agents(id),
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    layer text NOT NULL CHECK (layer IN ('experience','atom','scene','profile','work')),
    entry_key text NOT NULL CHECK (btrim(entry_key) <> ''),
    content text NOT NULL CHECK (btrim(content) <> ''),
    version integer NOT NULL CHECK (version > 0),
    status text NOT NULL DEFAULT 'active'
        CHECK (status IN ('active','superseded','archived','forgotten')),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (agent_id,id),
    UNIQUE (agent_id,layer,entry_key,version),
    CHECK (layer <> 'profile' OR entry_key = 'profile'),
    CHECK (layer <> 'experience' OR version = 1)
);
CREATE UNIQUE INDEX memory_current ON memory_entries(agent_id,layer,entry_key)
    WHERE status <> 'superseded';
CREATE INDEX memory_recall ON memory_entries(agent_id,layer,created_at DESC)
    WHERE status = 'active';

CREATE TABLE memory_sources (
    agent_id uuid NOT NULL,
    entry_id uuid NOT NULL,
    source_id uuid NOT NULL,
    PRIMARY KEY (agent_id,entry_id,source_id),
    FOREIGN KEY (agent_id,entry_id) REFERENCES memory_entries(agent_id,id),
    FOREIGN KEY (agent_id,source_id) REFERENCES memory_entries(agent_id,id)
);
