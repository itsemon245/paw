use chrono::{DateTime, Datelike, Timelike, Utc};
use paw_core::{Event, TrustLevel};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CronError {
    #[error("cron expression must have 5 whitespace-separated fields, found {0}")]
    FieldCount(usize),
    #[error("invalid cron field `{field}`: {detail}")]
    InvalidField { field: String, detail: String },
}

#[derive(Debug, Clone)]
struct FieldMatcher {
    allowed: Vec<u32>,
}

impl FieldMatcher {
    fn parse(raw: &str, min: u32, max: u32) -> Result<Self, CronError> {
        let mut allowed = Vec::new();
        for part in raw.split(',') {
            let part = part.trim();
            if part.is_empty() {
                return Err(CronError::InvalidField {
                    field: raw.to_owned(),
                    detail: "empty list segment".into(),
                });
            }
            let (range_part, step) = if let Some((lhs, rhs)) = part.split_once('/') {
                let step_val: u32 = rhs.parse().map_err(|_| CronError::InvalidField {
                    field: raw.to_owned(),
                    detail: format!("invalid step `{rhs}`"),
                })?;
                if step_val == 0 {
                    return Err(CronError::InvalidField {
                        field: raw.to_owned(),
                        detail: "step cannot be zero".into(),
                    });
                }
                (lhs, step_val)
            } else {
                (part, 1)
            };

            let (start, end) = if range_part == "*" {
                (min, max)
            } else if let Some((a, b)) = range_part.split_once('-') {
                let start_v: u32 = a.parse().map_err(|_| CronError::InvalidField {
                    field: raw.to_owned(),
                    detail: format!("invalid range start `{a}`"),
                })?;
                let end_v: u32 = b.parse().map_err(|_| CronError::InvalidField {
                    field: raw.to_owned(),
                    detail: format!("invalid range end `{b}`"),
                })?;
                if start_v < min || end_v > max || start_v > end_v {
                    return Err(CronError::InvalidField {
                        field: raw.to_owned(),
                        detail: format!("range `{a}-{b}` out of bounds ({min}..={max})"),
                    });
                }
                (start_v, end_v)
            } else {
                let single: u32 = range_part.parse().map_err(|_| CronError::InvalidField {
                    field: raw.to_owned(),
                    detail: format!("invalid value `{range_part}`"),
                })?;
                if single < min || single > max {
                    return Err(CronError::InvalidField {
                        field: raw.to_owned(),
                        detail: format!("value `{single}` out of bounds ({min}..={max})"),
                    });
                }
                (single, single)
            };

            let mut cur = start;
            while cur <= end {
                allowed.push(cur);
                cur = cur.saturating_add(step);
            }
        }
        allowed.sort_unstable();
        allowed.dedup();
        Ok(Self { allowed })
    }

    fn matches(&self, value: u32) -> bool {
        self.allowed.binary_search(&value).is_ok()
    }
}

/// Standard 5-field UTC cron schedule (`minute hour day-of-month month day-of-week`).
#[derive(Debug, Clone)]
pub struct CronSchedule {
    minute: FieldMatcher,
    hour: FieldMatcher,
    day: FieldMatcher,
    month: FieldMatcher,
    weekday: FieldMatcher,
}

impl CronSchedule {
    pub fn parse(expr: &str) -> Result<Self, CronError> {
        let parts: Vec<&str> = expr.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(CronError::FieldCount(parts.len()));
        }
        Ok(Self {
            minute: FieldMatcher::parse(parts[0], 0, 59)?,
            hour: FieldMatcher::parse(parts[1], 0, 23)?,
            day: FieldMatcher::parse(parts[2], 1, 31)?,
            month: FieldMatcher::parse(parts[3], 1, 12)?,
            weekday: FieldMatcher::parse(parts[4], 0, 6)?,
        })
    }

    pub fn matches(&self, dt: DateTime<Utc>) -> bool {
        let dow = dt.weekday().num_days_from_sunday();
        self.minute.matches(dt.minute())
            && self.hour.matches(dt.hour())
            && self.day.matches(dt.day())
            && self.month.matches(dt.month())
            && self.weekday.matches(dow)
    }
}

/// Registered recurring schedule entry.
#[derive(Debug, Clone)]
pub struct CronJobSpec {
    pub name: String,
    pub event_kind: String,
    pub schedule: CronSchedule,
    pub payload: Value,
}

/// Deterministic cron evaluator emitting `TrustLevel::SystemInternal` events.
#[derive(Debug, Default)]
pub struct CronScheduler {
    jobs: Vec<CronJobSpec>,
}

impl CronScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, job: CronJobSpec) {
        self.jobs.push(job);
    }

    /// Return all due events for the minute bucket of `now`, tagged with minute-scoped `dedupe_key`.
    pub fn due_events(&self, now: DateTime<Utc>) -> Vec<Event> {
        let minute_bucket = now.format("%Y-%m-%dT%H:%M").to_string();
        let mut events = Vec::new();
        for job in &self.jobs {
            if job.schedule.matches(now) {
                let mut event = Event::new(
                    format!("cron.{}", job.name),
                    job.event_kind.clone(),
                    TrustLevel::SystemInternal,
                    job.payload.clone(),
                );
                event.timestamp = now;
                event.dedupe_key = Some(format!("cron:{}:{minute_bucket}", job.name));
                events.push(event);
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cron_matches_exact_hour_and_step_minutes() {
        let sched = CronSchedule::parse("*/15 8,20 * * *").expect("valid cron");
        let hit = DateTime::parse_from_rfc3339("2026-12-24T08:30:00Z")
            .expect("dt")
            .with_timezone(&Utc);
        let miss = DateTime::parse_from_rfc3339("2026-12-24T08:31:00Z")
            .expect("dt")
            .with_timezone(&Utc);

        assert!(sched.matches(hit));
        assert!(!sched.matches(miss));
    }

    #[test]
    fn scheduler_emits_system_internal_event_with_minute_dedupe_key() {
        let mut scheduler = CronScheduler::new();
        scheduler.register(CronJobSpec {
            name: "morning_brief".into(),
            event_kind: "briefing.run".into(),
            schedule: CronSchedule::parse("0 8 * * *").expect("valid"),
            payload: json!({"edition": "morning"}),
        });
        let now = DateTime::parse_from_rfc3339("2026-12-24T08:00:00Z")
            .expect("dt")
            .with_timezone(&Utc);
        let events = scheduler.due_events(now);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].trust, TrustLevel::SystemInternal);
        assert_eq!(
            events[0].dedupe_key.as_deref(),
            Some("cron:morning_brief:2026-12-24T08:00")
        );
    }
}
