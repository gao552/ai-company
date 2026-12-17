use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveTime, Utc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kickoff {
    Department,
    Team,
}

impl Kickoff {
    pub fn name(self) -> &'static str {
        match self {
            Self::Department => "department",
            Self::Team => "team",
        }
    }
    pub fn required(department_leader: bool, has_reports: bool) -> Option<Self> {
        if department_leader {
            Some(Self::Department)
        } else if has_reports {
            Some(Self::Team)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct WorkPolicy {
    pub version: i32,
    pub weekdays: Vec<i16>,
    pub holidays: Vec<NaiveDate>,
    pub extra_days: Vec<NaiveDate>,
    pub report_at: Option<NaiveTime>,
}

impl WorkPolicy {
    pub fn valid(&self) -> bool {
        !self.weekdays.is_empty()
            && self.weekdays.iter().all(|d| (1..=7).contains(d))
            && !self.holidays.iter().any(|d| self.extra_days.contains(d))
    }

    pub fn is_workday(&self, day: NaiveDate) -> bool {
        self.extra_days.contains(&day)
            || (!self.holidays.contains(&day)
                && self
                    .weekdays
                    .contains(&(day.weekday().number_from_monday() as i16)))
    }

    pub fn due(&self, now: DateTime<Utc>) -> Option<(NaiveDate, DateTime<Utc>)> {
        let zone = FixedOffset::east_opt(8 * 3600).unwrap();
        let local = now.with_timezone(&zone);
        let day = local.date_naive();
        let at = self.report_at?;
        if !self.is_workday(day) || local.time() < at {
            return None;
        }
        Some((
            day,
            day.and_time(at).and_local_timezone(zone).single()?.to_utc(),
        ))
    }
}
