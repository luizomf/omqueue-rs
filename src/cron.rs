//! Five-field cron rules, matched against the calendar of a time zone.

use std::{fmt, str::FromStr};

use jiff::{Timestamp, civil::DateTime, tz::TimeZone};

/// A validated five-field expression. Keeps the original text for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cron {
    text: String,
    // Each set has bit N on when the field selects the value N.
    minutes: u64,
    hours: u64,
    month_days: u64,
    months: u64,
    week_days: u64,
    /// One matching day field is enough, instead of both.
    either_day: bool,
}

/// Why an expression was refused: the field and the reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronError(String);

/// One occurrence of a rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Due {
    pub at: Timestamp,
    /// The same minute on the zone's clock: `2027-01-01T09:00`.
    pub local_minute: String,
}

impl Cron {
    /// The newest due minute in (after, until], or None.
    ///
    /// A local minute that the zone skips is never due, and one that happens
    /// twice is due the first time only.
    pub fn newest_due(&self, zone: &TimeZone, after: Timestamp, until: Timestamp) -> Option<Due> {
        let after = after.as_second().div_euclid(60);
        let mut minute = until.as_second().div_euclid(60);
        // The offset hasn't changed since this minute. A skip on the UTC clock is
        // the same skip on the local one only as far as here.
        let mut steady_since = i64::MAX;
        while minute > after {
            let at = Timestamp::from_second(minute * 60).ok()?;
            if minute < steady_since {
                // `preceding` leaves out a change at the very instant it gets.
                let next_second = Timestamp::from_second(minute * 60 + 1).ok()?;
                steady_since = zone.preceding(next_second).next().map_or(after, |change| {
                    (change.timestamp().as_second() + 59).div_euclid(60)
                });
            }
            let local = zone.to_datetime(at);
            let skip = self.minutes_to_skip(local);
            if skip == 0 && zone.to_ambiguous_timestamp(local).earlier().ok()? == at {
                return Some(Due {
                    at,
                    local_minute: local.strftime("%Y-%m-%dT%H:%M").to_string(),
                });
            }
            minute = (minute - skip.max(1)).max(steady_since - 1);
        }
        None
    }

    /// How far back from `local` the nearest minute that may match is: 0 when
    /// `local` matches, else to the end of the previous minute, hour or day.
    fn minutes_to_skip(&self, local: DateTime) -> i64 {
        let selects = |set: u64, value: i8| set >> value & 1 == 1;
        let month_day = selects(self.month_days, local.day());
        let week_day = selects(self.week_days, local.weekday().to_sunday_zero_offset());
        let day = if self.either_day {
            month_day || week_day
        } else {
            month_day && week_day
        };
        let (hour, minute) = (i64::from(local.hour()), i64::from(local.minute()));
        if !day || !selects(self.months, local.month()) {
            hour * 60 + minute + 1
        } else if !selects(self.hours, local.hour()) {
            minute + 1
        } else {
            i64::from(!selects(self.minutes, local.minute()))
        }
    }
}

impl FromStr for Cron {
    type Err = CronError;

    fn from_str(text: &str) -> Result<Self, CronError> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, month_day, month, week_day] = fields[..] else {
            let count = fields.len();
            return Err(CronError(format!(
                "expected exactly five fields but received {count}"
            )));
        };
        Ok(Self {
            text: text.to_owned(),
            minutes: Field::new("minute", 0, 59).parse(minute)?,
            hours: Field::new("hour", 0, 23).parse(hour)?,
            month_days: Field::new("day of month", 1, 31).parse(month_day)?,
            months: Field::new("month", 1, 12).parse(month)?,
            // 7 is Sunday too.
            week_days: Field::new("day of week", 0, 7)
                .parse(week_day)
                .map(|days| days | days >> 7)?,
            // Traditional cron: what counts is how the field starts, so `1-31`
            // and `1,*` are not wildcards, and `*/2` is.
            either_day: !month_day.starts_with('*') && !week_day.starts_with('*'),
        })
    }
}

impl fmt::Display for Cron {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl fmt::Display for CronError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CronError {}

struct Field {
    name: &'static str,
    min: u32,
    max: u32,
}

impl Field {
    const fn new(name: &'static str, min: u32, max: u32) -> Self {
        Self { name, min, max }
    }

    /// The set of values that a comma-separated list selects.
    fn parse(&self, list: &str) -> Result<u64, CronError> {
        list.split(',')
            .try_fold(0, |set, item| Ok(set | self.parse_item(item)?))
    }

    /// `*`, `N` or `N-M`; the first and the last take a `/STEP`.
    fn parse_item(&self, item: &str) -> Result<u64, CronError> {
        if item.is_empty() {
            return Err(self.error("list contains an empty item"));
        }
        let (base, step) = match item.split_once('/') {
            None => (item, None),
            Some((_, step)) if step.contains('/') => {
                return Err(self.error("item contains more than one step separator"));
            }
            Some((base, step)) => (base, Some(self.number(step, 1)?)),
        };
        let (start, end) = match base.split_once('-') {
            _ if base == "*" => (self.min, self.max),
            None if step.is_some() => {
                return Err(self.error("step requires a wildcard or range"));
            }
            None => {
                let value = self.number(base, self.min)?;
                (value, value)
            }
            Some((_, end)) if end.contains('-') => {
                return Err(self.error("item contains more than one range separator"));
            }
            Some((start, end)) => (self.number(start, self.min)?, self.number(end, self.min)?),
        };
        if start > end {
            return Err(self.error(&format!("range descends from {start} to {end}")));
        }
        let step = step.unwrap_or(1);
        Ok((start..=end)
            .filter(|value| (value - start).is_multiple_of(step))
            .fold(0, |set, value| set | 1 << value))
    }

    fn number(&self, text: &str, min: u32) -> Result<u32, CronError> {
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(self.error("contains a non-numeric value"));
        }
        match text.parse() {
            Ok(value) if (min..=self.max).contains(&value) => Ok(value),
            _ => Err(self.error(&format!("value is outside {min}..{}", self.max))),
        }
    }

    fn error(&self, reason: &str) -> CronError {
        CronError(format!("{} {reason}", self.name))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use jiff::SignedDuration;
    use serde::Deserialize;

    use super::*;

    /// What the TypeScript omqueue answers; `generate.mjs` writes it.
    #[derive(Deserialize)]
    struct Golden {
        due: Vec<Window>,
        invalid: BTreeMap<String, String>,
    }

    #[derive(Deserialize)]
    struct Window {
        zone: String,
        cron: String,
        after: Timestamp,
        until: Timestamp,
        /// Every due instant in (after, until], with its local minute.
        due: BTreeMap<Timestamp, String>,
    }

    fn golden() -> Golden {
        serde_json::from_str(include_str!("../tests/fixtures/cron/golden.json")).unwrap()
    }

    #[test]
    fn fires_when_the_typescript_scheduler_does() {
        for window in golden().due {
            let cron: Cron = window.cron.parse().unwrap();
            let zone = TimeZone::get(&window.zone).unwrap();
            let check = |after, until, expected: Option<&Due>| {
                assert_eq!(
                    cron.newest_due(&zone, after, until).as_ref(),
                    expected,
                    "'{cron}' in {}, after {after} until {until}",
                    window.zone
                );
            };
            let mut newest = None;
            let mut accounted = window.after;
            for (at, local_minute) in window.due {
                let before = at - SignedDuration::from_mins(1);
                check(window.after, before, newest.as_ref());
                check(accounted, before, None);
                newest = Some(Due { at, local_minute });
                check(window.after, at, newest.as_ref());
                accounted = at;
            }
            check(window.after, window.until, newest.as_ref());
            check(accounted, window.until, None);
        }
    }

    #[test]
    fn refuses_what_the_typescript_parser_does() {
        for (text, reason) in golden().invalid {
            assert_eq!(text.parse::<Cron>(), Err(CronError(reason)), "'{text}'");
        }
    }

    #[test]
    fn refuses_a_blank_expression() {
        for text in ["", " \t"] {
            let error = text.parse::<Cron>().unwrap_err();
            assert_eq!(
                error.to_string(),
                "expected exactly five fields but received 0"
            );
        }
    }

    #[test]
    fn shows_the_original_text() {
        let text = " 00  9 *\t* 1-5 ";
        assert_eq!(text.parse::<Cron>().unwrap().to_string(), text);
    }

    /// Minute by minute this would take minutes, not milliseconds.
    #[test]
    fn answers_over_a_long_gap() {
        let cron: Cron = "0 0 30 2 *".parse().unwrap();
        let zone = TimeZone::get("America/New_York").unwrap();
        let after = "1970-01-01T00:00Z".parse().unwrap();
        let until = "2026-01-01T00:00Z".parse().unwrap();
        assert_eq!(cron.newest_due(&zone, after, until), None);
    }
}
