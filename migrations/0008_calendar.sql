-- One company per instance. The default work week is Monday to Friday (ISO).
CREATE TABLE work_policy (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    weekdays smallint[] NOT NULL DEFAULT '{1,2,3,4,5}'
        CHECK (cardinality(weekdays)>0 AND weekdays <@ '{1,2,3,4,5,6,7}'::smallint[]),
    holidays date[] NOT NULL DEFAULT '{}',
    extra_days date[] NOT NULL DEFAULT '{}',
    report_at time DEFAULT '18:00',
    version integer NOT NULL DEFAULT 1 CHECK (version>0),
    CHECK (NOT (holidays && extra_days))
);
INSERT INTO work_policy DEFAULT VALUES;

CREATE TABLE daily_report_reminders (
    employment_id uuid NOT NULL REFERENCES employments(id),
    work_date date NOT NULL,
    due_at timestamptz NOT NULL,
    policy_version integer NOT NULL,
    PRIMARY KEY (employment_id,work_date)
);

-- Existing assignments keep their previous terms until a new acceptance.
ALTER TABLE tasks ADD COLUMN pending_kickoff text
    CHECK (pending_kickoff IN ('department','team') AND state IN ('working','blocked')
           OR pending_kickoff IS NULL);
