-- A job is bound to one employment, task revision and work phase. Later
-- inspection feedback can prompt a new association without advancing the task.
ALTER TABLE runtime_jobs ADD COLUMN association_event uuid;
