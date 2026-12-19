-- Extend task_bindings to support structured reference contracts (`artifact`,
-- `git_ref`, `manifest`) for large/binary engineering deliverables.
ALTER TABLE task_bindings DROP CONSTRAINT IF EXISTS task_bindings_kind_check;
ALTER TABLE task_bindings ADD CONSTRAINT task_bindings_kind_check
    CHECK (kind IN ('integer', 'text', 'artifact', 'git_ref', 'manifest'));
