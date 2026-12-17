-- Scrub previously cached bearer responses, including requests with a query string.
UPDATE api_idempotency_keys
SET response_body = (response_body - 'token') || '{"already_issued":true}'::jsonb
WHERE response_body ? 'token';

CREATE TABLE tool_requests (
    actor_kind text NOT NULL CHECK (actor_kind IN ('human','employment')),
    actor_id uuid NOT NULL,
    request_key text NOT NULL CHECK (char_length(request_key) BETWEEN 1 AND 200),
    fingerprint bytea NOT NULL,
    resource_id uuid NOT NULL,
    PRIMARY KEY (actor_kind, actor_id, request_key)
);
