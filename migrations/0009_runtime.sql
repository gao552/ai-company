CREATE TABLE runtime_jobs (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    employment_id uuid NOT NULL REFERENCES employments(id),
    prompt text NOT NULL CHECK (btrim(prompt)<>''),
    meeting_turn boolean NOT NULL DEFAULT false,
    progress text NOT NULL DEFAULT '',
    state text NOT NULL DEFAULT 'ready' CHECK (state IN ('ready','waiting','done','failed')),
    queue_position bigserial NOT NULL,
    steps bigint NOT NULL DEFAULT 0,
    input_tokens bigint NOT NULL DEFAULT 0,
    output_tokens bigint NOT NULL DEFAULT 0,
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX runtime_ready ON runtime_jobs(queue_position) WHERE state='ready';
