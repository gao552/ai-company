CREATE TABLE tasks (
    id uuid PRIMARY KEY,
    parent_id uuid REFERENCES tasks(id),
    human_reviewer uuid REFERENCES human_principals(id),
    objective text NOT NULL CHECK (btrim(objective) <> ''),
    criteria text NOT NULL CHECK (btrim(criteria) <> ''),
    pending_objective text CHECK (btrim(pending_objective) <> ''),
    pending_criteria text CHECK (btrim(pending_criteria) <> ''),
    candidate uuid REFERENCES employments(id),
    assignee uuid REFERENCES employments(id),
    state text NOT NULL CHECK (state IN ('proposed','declined','working','blocked','submitted','completed')),
    delivery text,
    version integer NOT NULL CHECK (version > 0),
    CHECK ((parent_id IS NULL) = (human_reviewer IS NOT NULL)),
    CHECK (parent_id <> id),
    CHECK ((state IN ('proposed','declined')) = (assignee IS NULL)),
    CHECK ((state IN ('submitted','completed')) = (delivery IS NOT NULL)),
    CHECK (candidate IS NULL OR state IN ('proposed','working','blocked')),
    CHECK (state <> 'proposed' OR candidate IS NOT NULL),
    CHECK (candidate <> assignee),
    CHECK ((pending_objective IS NULL) = (pending_criteria IS NULL)),
    CHECK (pending_objective IS NULL OR (state IN ('working','blocked') AND candidate IS NULL))
);
CREATE INDEX tasks_parent ON tasks(parent_id);
CREATE INDEX tasks_candidate ON tasks(candidate);
CREATE INDEX tasks_assignee ON tasks(assignee);

CREATE TABLE task_dependencies (
    task_id uuid NOT NULL REFERENCES tasks(id),
    prerequisite uuid NOT NULL REFERENCES tasks(id),
    PRIMARY KEY (task_id, prerequisite),
    CHECK (task_id <> prerequisite)
);

-- One immutable snapshot per successful transition, including returned deliveries.
CREATE TABLE task_events (
    task_id uuid NOT NULL REFERENCES tasks(id),
    version integer NOT NULL,
    actor_human uuid REFERENCES human_principals(id),
    actor_employment uuid REFERENCES employments(id),
    action text NOT NULL,
    note text NOT NULL,
    snapshot jsonb NOT NULL,
    occurred_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (task_id,version),
    CHECK (num_nonnulls(actor_human,actor_employment)=1)
);
