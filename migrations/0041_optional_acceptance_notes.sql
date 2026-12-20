-- An empty string means the assigner supplied no separate acceptance notes.
-- Keep NOT NULL and the paired pending_objective/pending_criteria constraint.
ALTER TABLE tasks
    DROP CONSTRAINT tasks_criteria_check,
    DROP CONSTRAINT tasks_pending_criteria_check;
