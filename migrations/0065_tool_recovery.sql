-- Preserve the last committed step. A crashed attempt can be one step ahead
-- of it, so a job id and step alone do not identify the effects to verify.
ALTER TABLE runtime_jobs
    ADD COLUMN recovery_attempt uuid REFERENCES work_attempts(id),
    ADD COLUMN recovery_note text,
    ADD CHECK (recovery_attempt IS NULL OR state <> 'ready');
