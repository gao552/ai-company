CREATE TABLE documents (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    title text NOT NULL CHECK (btrim(title) <> ''),
    content text NOT NULL CHECK (btrim(content) <> ''),
    department_id uuid REFERENCES departments(id),
    position_id uuid REFERENCES positions(id),
    version integer NOT NULL DEFAULT 1 CHECK (version > 0),
    withdrawn boolean NOT NULL DEFAULT false,
    updated_at timestamptz NOT NULL DEFAULT now()
);
