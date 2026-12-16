ALTER TABLE human_principals ADD COLUMN is_owner boolean NOT NULL DEFAULT false;
UPDATE human_principals SET is_owner = true WHERE id IN (SELECT owner_id FROM companies);
CREATE UNIQUE INDEX human_single_owner ON human_principals ((true)) WHERE is_owner;
ALTER TABLE human_credentials ADD COLUMN expires_at timestamptz;
CREATE UNIQUE INDEX active_bearer_digest ON human_credentials(secret_hash)
    WHERE revoked_at IS NULL AND credential_type = 'bearer_token';
