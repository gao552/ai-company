-- Only a waiting execution or integration can request an action from the owner.
ALTER TABLE runtime_jobs ADD COLUMN owner_request text
    CHECK (owner_request IS NULL OR
        (state='waiting' AND purpose IS NOT NULL AND purpose IN ('execute','integrate')
         AND btrim(owner_request)<>'' AND char_length(owner_request)<=300));
