//! What the state directory's JSON files and the documents users send hold.

use std::fmt;
use std::path::Path;

use jiff::{Timestamp, Unit};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::cron::Cron;

pub const VERSION: u32 = 1;
pub const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_LABEL_BYTES: usize = 256;
const MAX_SCHEDULE_ID_BYTES: usize = 200;

/// A mistake in what the user sent: exit code 2.
#[derive(Debug)]
pub struct Invalid(pub String);

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Invalid {}

/// No job or schedule has this id: exit code 3.
#[derive(Debug)]
pub struct NotFound(pub String);

impl fmt::Display for NotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no such {}", self.0)
    }
}

impl std::error::Error for NotFound {}

fn invalid<T>(message: impl Into<String>) -> Result<T, Invalid> {
    Err(Invalid(message.into()))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Command {
    pub executable: String,
    #[serde(default)]
    pub arguments: Vec<String>,
    pub working_directory: String,
}

/// What to run: the part a job and a schedule share.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Work {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency_key: Option<String>,
    pub command: Command,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// The document `omq submit` takes.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JobDocument {
    label: Option<String>,
    concurrency_key: Option<String>,
    command: Command,
    stdin: Option<String>,
    timeout_ms: Option<u64>,
}

/// The document `omq schedule-add` takes and `omq export` prints.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScheduleDocument {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency_key: Option<String>,
    pub command: Command,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frontier: Option<Timestamp>,
}

fn parse<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, Invalid> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return invalid(format!("the document is over {MAX_DOCUMENT_BYTES} bytes"));
    }
    serde_json::from_slice(bytes).map_err(|error| Invalid(format!("invalid document: {error}")))
}

impl Work {
    fn validate(self) -> Result<Self, Invalid> {
        if let Some(label) = &self.label
            && (label.trim().is_empty() || label.contains('\0') || label.len() > MAX_LABEL_BYTES)
        {
            return invalid(format!(
                "label must be nonblank, without null bytes, at most {MAX_LABEL_BYTES} bytes"
            ));
        }
        if self.concurrency_key.as_deref().is_some_and(str::is_empty) {
            return invalid("concurrencyKey must not be empty");
        }
        let command = &self.command;
        for (name, path) in [
            ("executable", &command.executable),
            ("workingDirectory", &command.working_directory),
        ] {
            if !Path::new(path).is_absolute() {
                return invalid(format!("command.{name} must be an absolute path"));
            }
        }
        let has_null = |text: &String| text.contains('\0');
        if has_null(&command.executable)
            || has_null(&command.working_directory)
            || command.arguments.iter().any(has_null)
        {
            return invalid("command must not contain null bytes");
        }
        if self.timeout_ms == Some(0) {
            return invalid("timeoutMs must be positive");
        }
        Ok(self)
    }
}

/// `queue/<id>/job.json`, which follows the job to `done/`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub v: u32,
    pub id: String,
    #[serde(flatten)]
    pub work: Work,
    pub created_at: Timestamp,
    pub origin: Origin,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Origin {
    Manual,
    Schedule {
        schedule_id: String,
        scheduled_at: Timestamp,
        local_minute: Option<String>,
        time_zone: Option<String>,
        lateness_ms: i64,
    },
}

impl Origin {
    pub fn schedule_id(&self) -> Option<&str> {
        match self {
            Self::Manual => None,
            Self::Schedule { schedule_id, .. } => Some(schedule_id),
        }
    }
}

impl Job {
    /// A job from a submitted document, with its standard input.
    pub fn from_document(bytes: &[u8]) -> Result<(Self, Option<String>), Invalid> {
        let document: JobDocument = parse(bytes)?;
        let work = Work {
            label: document.label,
            concurrency_key: document.concurrency_key,
            command: document.command,
            timeout_ms: document.timeout_ms,
        }
        .validate()?;
        let job = Self {
            v: VERSION,
            id: Uuid::now_v7().to_string(),
            work,
            created_at: now(),
            origin: Origin::Manual,
        };
        Ok((job, document.stdin))
    }
}

/// `schedules/<id>.json`: written once by `schedule-add`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Schedule {
    pub v: u32,
    pub id: String,
    #[serde(flatten)]
    pub work: Work,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    pub created_at: Timestamp,
    #[serde(flatten)]
    pub when: When,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
pub enum When {
    Once {
        at: Timestamp,
    },
    Cron {
        cron: String,
        time_zone: String,
        /// Minutes up to this one are accounted for.
        frontier: Timestamp,
    },
}

impl Schedule {
    pub fn from_document(bytes: &[u8]) -> Result<Self, Invalid> {
        let document: ScheduleDocument = parse(bytes)?;
        let created_at = now();
        let work = Work {
            label: document.label,
            concurrency_key: document.concurrency_key,
            command: document.command,
            timeout_ms: document.timeout_ms,
        }
        .validate()?;
        let id = document
            .schedule_id
            .unwrap_or_else(|| Uuid::now_v7().to_string());
        check_schedule_id(&id)?;
        for (name, instant) in [("at", document.at), ("frontier", document.frontier)] {
            if instant.is_some_and(|instant| minute(instant) != instant) {
                return invalid(format!("{name} must be a whole minute"));
            }
        }
        let when = match (document.at, document.cron, document.time_zone) {
            // OMQueue's documents carry a zone on one-shots too; it means nothing.
            (Some(at), None, _) => When::Once { at },
            (None, Some(cron), Some(time_zone)) => {
                cron.parse::<Cron>()
                    .map_err(|error| Invalid(format!("cron: {error}")))?;
                zone(&time_zone)?;
                When::Cron {
                    cron,
                    time_zone,
                    frontier: document
                        .frontier
                        .unwrap_or_else(|| minute_before(minute(created_at))),
                }
            }
            _ => return invalid("a schedule needs either `at`, or `cron` with `timeZone`"),
        };
        Ok(Self {
            v: VERSION,
            id,
            work,
            stdin: document.stdin,
            created_at,
            when,
        })
    }

    /// The portable document: adding it elsewhere makes the same schedule.
    pub fn into_document(self) -> ScheduleDocument {
        let (at, cron, time_zone) = match self.when {
            When::Once { at } => (Some(at), None, None),
            When::Cron {
                cron, time_zone, ..
            } => (None, Some(cron), Some(time_zone)),
        };
        ScheduleDocument {
            schedule_id: None,
            label: self.work.label,
            concurrency_key: self.work.concurrency_key,
            command: self.work.command,
            stdin: self.stdin,
            timeout_ms: self.work.timeout_ms,
            at,
            cron,
            time_zone,
            frontier: None,
        }
    }
}

/// `schedules/<id>.state`: written by the loop alone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleState {
    pub v: u32,
    /// The newest occurrence fired or skipped.
    pub frontier: Option<Timestamp>,
    pub last_skipped_at: Option<Timestamp>,
    pub ended: Option<Ended>,
    pub ended_at: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Ended {
    Completed,
    Removed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "camelCase")]
pub enum State {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        })
    }
}

/// `status.json`: how a job ended.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub v: u32,
    pub state: State,
    pub outcome: Outcome,
    pub started_at: Option<Timestamp>,
    pub finished_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    pub code: String,
    pub reason: Option<String>,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<String>,
    pub diagnostic: String,
}

impl Outcome {
    pub fn new(code: &str, diagnostic: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            reason: None,
            exit_code: None,
            exit_signal: None,
            diagnostic: diagnostic.into(),
        }
    }

    pub fn unknown(reason: &str, diagnostic: impl Into<String>) -> Self {
        Self {
            reason: Some(reason.to_owned()),
            ..Self::new("EXECUTION_OUTCOME_UNKNOWN", diagnostic)
        }
    }

    pub fn cancelled(diagnostic: impl Into<String>) -> Self {
        Self::new("CANCELLATION_CONFIRMED", diagnostic)
    }

    pub fn state(&self) -> State {
        match self.code.as_str() {
            "COMMAND_SUCCEEDED" => State::Succeeded,
            "CANCELLATION_CONFIRMED" => State::Cancelled,
            "EXECUTION_OUTCOME_UNKNOWN" => State::Unknown,
            _ => State::Failed,
        }
    }

    pub fn into_status(self, started_at: Option<Timestamp>, finished_at: Timestamp) -> Status {
        Status {
            v: VERSION,
            state: self.state(),
            outcome: self,
            started_at,
            finished_at,
        }
    }
}

/// `pid`: who runs a job, written before its command may start.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Process {
    pub v: u32,
    pub pid: i32,
    pub start_time: String,
    pub boot_id: String,
    pub started_at: Timestamp,
}

/// Now, to the millisecond.
pub fn now() -> Timestamp {
    let now = Timestamp::now();
    now.round(Unit::Millisecond).unwrap_or(now)
}

/// The start of the minute an instant is in.
pub fn minute(instant: Timestamp) -> Timestamp {
    let second = instant.as_second();
    Timestamp::from_second(second - second.rem_euclid(60)).unwrap_or(instant)
}

pub fn minute_before(instant: Timestamp) -> Timestamp {
    Timestamp::from_second(instant.as_second() - 60).unwrap_or(instant)
}

/// The one id a schedule's occurrence can have: ordered by its minute like a
/// `UUIDv7`, with a hash where the random bits go.
pub fn occurrence_id(schedule_id: &str, at: Timestamp) -> String {
    let digest = Sha256::digest(format!("{schedule_id}\n{}", at.as_second()));
    let mut bits = [0; 10];
    bits.copy_from_slice(&digest[..10]);
    let millis = u64::try_from(at.as_millisecond()).unwrap_or(0);
    uuid::Builder::from_unix_timestamp_millis(millis, &bits)
        .into_uuid()
        .to_string()
}

/// Whether a job is one of a schedule's: the id has the minute, and only that
/// schedule's hash of it.
pub fn is_occurrence_of(job_id: &str, schedule_id: &str) -> bool {
    Uuid::try_parse(job_id)
        .ok()
        .and_then(|id| id.get_timestamp())
        .and_then(|at| i64::try_from(at.to_unix().0).ok())
        .and_then(|seconds| Timestamp::from_second(seconds).ok())
        .is_some_and(|at| occurrence_id(schedule_id, at) == job_id)
}

/// Ids become file names, so nothing else may pass.
pub fn check_job_id(id: &str) -> Result<(), Invalid> {
    match Uuid::try_parse(id) {
        Ok(uuid) if uuid.to_string() == id => Ok(()),
        _ => invalid(format!("not a job id: {id}")),
    }
}

pub fn check_schedule_id(id: &str) -> Result<(), Invalid> {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-';
    if id.is_empty() || id.len() > MAX_SCHEDULE_ID_BYTES || !id.bytes().all(allowed) {
        return invalid(format!(
            "a schedule id is 1 to {MAX_SCHEDULE_ID_BYTES} letters, digits, `_` or `-`"
        ));
    }
    Ok(())
}

pub fn zone(name: &str) -> Result<jiff::tz::TimeZone, Invalid> {
    jiff::tz::TimeZone::get(name).map_err(|_| Invalid(format!("unknown time zone: {name}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work(extra: &str) -> Vec<u8> {
        format!(r#"{{"command":{{"executable":"/bin/true","workingDirectory":"/"}}{extra}}}"#)
            .into_bytes()
    }

    #[test]
    fn an_occurrence_always_has_the_same_id_and_ids_follow_time() {
        let at: Timestamp = "2027-01-01T12:00:00Z".parse().unwrap();
        let next: Timestamp = "2027-01-01T12:01:00Z".parse().unwrap();
        assert_eq!(occurrence_id("a", at), occurrence_id("a", at));
        assert_ne!(occurrence_id("a", at), occurrence_id("b", at));
        assert!(occurrence_id("a", at) < occurrence_id("a", next));
        check_job_id(&occurrence_id("a", at)).unwrap();
    }

    #[test]
    fn ids_that_could_leave_the_directory_are_refused() {
        for id in ["", "..", "a/b", "a.b", "é"] {
            check_schedule_id(id).unwrap_err();
            check_job_id(id).unwrap_err();
        }
        check_schedule_id("f43dc902-7a42_X").unwrap();
    }

    #[test]
    fn a_document_with_mistakes_is_refused() {
        Job::from_document(&work("")).unwrap();
        for extra in [
            r#","label":"  ""#,
            r#","concurrencyKey":"""#,
            r#","timeoutMs":0"#,
            r#","typo":1"#,
        ] {
            Job::from_document(&work(extra)).unwrap_err();
        }
        let relative = br#"{"command":{"executable":"true","workingDirectory":"/"}}"#;
        Job::from_document(relative).unwrap_err();
    }

    #[test]
    fn a_schedule_is_a_one_shot_or_a_cron() {
        let once = r#","at":"2027-01-01T09:00:00-03:00""#;
        let schedule = Schedule::from_document(&work(once)).unwrap();
        let at = "2027-01-01T12:00:00Z".parse().unwrap();
        assert_eq!(schedule.when, When::Once { at });

        let cron = r#","cron":"15 5 * * *","timeZone":"America/Sao_Paulo""#;
        let schedule = Schedule::from_document(&work(cron)).unwrap();
        let When::Cron { frontier, .. } = schedule.when else {
            panic!("not a cron");
        };
        assert_eq!(frontier, minute_before(minute(schedule.created_at)));

        for extra in [
            "",
            r#","at":"2027-01-01T12:00:30Z""#,
            r#","cron":"15 5 * * *""#,
            r#","cron":"15 5 * *","timeZone":"UTC""#,
            r#","cron":"15 5 * * *","timeZone":"Mars/Base""#,
            r#","at":"2027-01-01T12:00:00Z","cron":"* * * * *","timeZone":"UTC""#,
        ] {
            Schedule::from_document(&work(extra)).unwrap_err();
        }
    }

    #[test]
    fn a_schedule_file_reads_back_as_it_was() {
        for extra in [
            r#","at":"2027-01-01T12:00:00Z","stdin":"x""#,
            r#","cron":"* * * * *","timeZone":"UTC","timeoutMs":5,"label":"l""#,
        ] {
            let schedule = Schedule::from_document(&work(extra)).unwrap();
            let read: Schedule =
                serde_json::from_slice(&serde_json::to_vec(&schedule).unwrap()).unwrap();
            assert_eq!(read.when, schedule.when);
            assert_eq!(read.work, schedule.work);
            assert_eq!(read.stdin, schedule.stdin);
        }
    }
}
