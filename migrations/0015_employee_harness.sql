-- Private continuation, never selected by scoped_runtime_jobs or task events.
-- Store as bytes so escaped NULs in provider messages survive PostgreSQL.
ALTER TABLE runtime_jobs ADD COLUMN tool_session bytea;
