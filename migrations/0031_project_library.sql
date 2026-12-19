-- Versions reference immutable originals. The audience belongs to the version,
-- so a later publication cannot silently replace a task input or expand its audience.
CREATE TABLE project_library (
    project_id uuid NOT NULL REFERENCES projects(id),
    document uuid NOT NULL,
    revision integer NOT NULL CHECK (revision>0),
    title text NOT NULL CHECK (length(btrim(title)) BETWEEN 1 AND 200),
    category text NOT NULL CHECK (length(category)<=200),
    material_id uuid NOT NULL REFERENCES meeting_materials(id),
    publisher uuid REFERENCES employments(id),
    readers uuid[],
    audience_version integer NOT NULL DEFAULT 1 CHECK (audience_version>0),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY(project_id,document,revision),
    UNIQUE(project_id,material_id)
);
CREATE TABLE project_receipts (
    project_id uuid NOT NULL,
    material_id uuid NOT NULL,
    employee uuid NOT NULL REFERENCES employments(id),
    seen_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY(project_id,material_id) REFERENCES project_library(project_id,material_id),
    PRIMARY KEY(project_id,material_id,employee)
);
CREATE VIEW project_readers AS
SELECT d.project_id,d.material_id,m.employee
FROM project_library d JOIN active_project_members m ON m.project_id=d.project_id
WHERE d.publisher=m.employee OR m.employee=ANY(d.readers)
   OR (d.readers IS NULL AND m.support_until IS NULL);

CREATE VIEW project_updates AS
SELECT d.project_id,d.document,d.material_id,d.revision,d.title,d.created_at,r.employee
FROM project_library d JOIN project_readers r USING(project_id,material_id)
WHERE r.employee IS DISTINCT FROM d.publisher AND NOT EXISTS(
    SELECT FROM project_receipts a WHERE a.employee=r.employee
      AND a.project_id=d.project_id AND a.material_id=d.material_id);

ALTER VIEW material_readers RENAME TO meeting_readers;
CREATE VIEW material_readers AS
SELECT * FROM meeting_readers
UNION ALL
SELECT material_id,employee FROM project_readers;

CREATE VIEW task_materials AS
SELECT t.id AS task_id,t.project_id,l.material_id,l.document,l.revision,l.title,r.ordinal
FROM tasks t CROSS JOIN LATERAL jsonb_array_elements(t.brief->'spec_refs')
 WITH ORDINALITY AS r(ref,ordinal)
JOIN project_library l ON l.project_id=t.project_id AND l.material_id::text=r.ref->>'id'
WHERE r.ref->>'kind'='project_material';

CREATE VIEW project_job_scope AS
SELECT j.id job_id,m.project_id,m.employee,m.support_until
FROM runtime_jobs j LEFT JOIN tasks t ON t.id=j.task_id
LEFT JOIN employee_plans ap ON ap.job_id=j.id
JOIN active_project_members m ON m.project_id=coalesce(t.project_id,ap.consultation)
    AND m.employee=j.employment_id
WHERE j.purpose IN ('execute','review','integrate','plan','unblock','reflect','agenda');

-- At most one extra reference at a time. Reading does not edit the task contract.
CREATE TABLE project_job_reads (
    job_id uuid PRIMARY KEY REFERENCES runtime_jobs(id),
    project_id uuid NOT NULL,
    material_id uuid NOT NULL,
    FOREIGN KEY(project_id,material_id) REFERENCES project_library(project_id,material_id)
);

ALTER VIEW job_materials RENAME TO meeting_job_materials;
CREATE VIEW job_materials AS
SELECT job_id,material_id,ordinal::bigint FROM meeting_job_materials
UNION ALL
SELECT j.id,a.material_id,a.ordinal
FROM runtime_jobs j JOIN task_materials a ON a.task_id=j.task_id
JOIN project_readers r ON r.project_id=a.project_id AND r.material_id=a.material_id AND r.employee=j.employment_id
WHERE j.purpose IN ('execute','review','integrate','plan','unblock','reflect','agenda')
  AND j.meeting_id IS NULL
UNION ALL
SELECT s.job_id,x.material_id,1000::bigint FROM project_job_scope s
JOIN project_job_reads x ON x.job_id=s.job_id AND x.project_id=s.project_id
JOIN project_readers r ON r.employee=s.employee AND r.material_id=x.material_id AND r.project_id=s.project_id;

-- Invitation decisions are employee work, separate from project access.
CREATE VIEW pending_project_invitations AS
SELECT m.employee,m.project_id,p.name,m.reports_to,m.support_until,m.invitation,ap.job_id
FROM project_members m JOIN projects p ON p.id=m.project_id
JOIN employee_plans ap ON ap.id=m.invitation
WHERE m.status='invited' AND p.archived_at IS NULL AND ap.closed_at IS NULL
  AND (m.support_until IS NULL OR m.support_until>now());
