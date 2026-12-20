-- Private, one-turn search criteria. Neither a result cache nor a field of
-- scoped_runtime_jobs, public progress, task history or meeting minutes.
ALTER TABLE runtime_jobs ADD COLUMN team_lookup jsonb
    CHECK (jsonb_typeof(team_lookup)='object');

-- An archived or forgotten cooperation note must stay retired even when
-- the author later starts a new note for the same colleague.
DROP INDEX memory_current;
CREATE UNIQUE INDEX memory_current ON memory_entries(agent_id,layer,entry_key)
    WHERE status='active' OR (status<>'superseded'
        AND NOT (layer='work' AND entry_key LIKE 'cooperation/%'));

-- Reviews and unblock requests run on a child. Use the parent for the
-- manager's authority, just as when assigning a new package.
CREATE VIEW team_jobs AS
SELECT j.id,j.employment_id,j.agent_id,j.purpose,j.state,j.steps,
       h.department_id,parent.id AS scope_task,t.objective,
       CASE WHEN j.purpose IN ('review','unblock') THEN t.assignee END AS focus
FROM scoped_runtime_jobs j
JOIN employments h ON h.id=j.employment_id
JOIN tasks t ON t.id=j.task_id AND t.autonomous
JOIN tasks parent ON parent.id=CASE WHEN j.purpose IN ('review','unblock')
                                    THEN t.parent_id ELSE t.id END
                  AND parent.assignee=j.employment_id
WHERE j.purpose IN ('plan','integrate','review','unblock')
  AND task_manager(parent.id,j.employment_id)
  AND (parent.project_id IS NULL OR parent.project_department_id=h.department_id);
