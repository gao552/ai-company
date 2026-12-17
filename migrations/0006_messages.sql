-- An unacknowledged inbox entry is the durable message-received event.
CREATE TABLE employee_messages (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    sender_id uuid NOT NULL REFERENCES employments(id),
    recipient_id uuid NOT NULL REFERENCES employments(id),
    request_id uuid NOT NULL,
    body text NOT NULL CHECK (btrim(body) <> ''),
    sent_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    acknowledged_at timestamptz,
    UNIQUE (sender_id, request_id)
);
CREATE INDEX employee_inbox ON employee_messages(recipient_id, sent_at, id);
CREATE INDEX employee_pending ON employee_messages(recipient_id, sent_at, id)
    WHERE acknowledged_at IS NULL;
