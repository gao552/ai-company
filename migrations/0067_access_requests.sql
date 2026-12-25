-- Ordinary assistance never grants access. Both kinds pause the same job.
ALTER TABLE runtime_jobs ADD COLUMN access_kind text
    CHECK (access_kind IS NULL OR (access_kind IN ('material','environment') AND owner_request IS NOT NULL));
