-- A self-description belongs to a person. Keep the version when cleared so
-- an old draft cannot resurrect content after the employee withdraws it.
CREATE TABLE professional_introductions (
    agent_id uuid PRIMARY KEY REFERENCES agents(id),
    introduction text NOT NULL CHECK (char_length(introduction) <= 320),
    version integer NOT NULL DEFAULT 1 CHECK (version > 0)
);

-- For the employee's own context. Team queries read only the introduction
-- column above, never the private fields of the work profile.
CREATE VIEW employee_professional_profiles AS
SELECT w.employment_id, w.profile || jsonb_build_object(
    'introduction', coalesce(i.introduction, ''),
    'introduction_version', coalesce(i.version, 0)
) AS profile
FROM employee_work_profiles w
JOIN employments e ON e.id=w.employment_id
LEFT JOIN professional_introductions i ON i.agent_id=e.agent_id;
