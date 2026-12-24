//! The commands that read the state directory, or leave a request in it.

use std::fs::{self, File};
use std::io::{self, Read as _, Write};
use std::path::Path;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::Config;
use crate::engine::{ClockHold, MIN_FREE_BYTES, Troubles, free_bytes, modified};
use crate::files;
use crate::model::{
    Ended, Job, MAX_DOCUMENT_BYTES, NotFound, Schedule, ScheduleState, State, When, Work,
    check_job_id, check_schedule_id, now,
};
use crate::spool::{Found, Place, Record, Spool};

/// Reads a document from a file or, for `-`, from standard input.
pub fn read_document(source: &str) -> Result<Vec<u8>> {
    let limit = MAX_DOCUMENT_BYTES as u64 + 1;
    let mut bytes = Vec::new();
    if source == "-" {
        io::stdin().lock().take(limit).read_to_end(&mut bytes)?;
    } else {
        File::open(source)
            .with_context(|| format!("cannot read {source}"))?
            .take(limit)
            .read_to_end(&mut bytes)?;
    }
    Ok(bytes)
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    writeln!(io::stdout(), "{}", serde_json::to_string(value)?)?;
    Ok(())
}

pub fn submit(spool: &Spool, document: &[u8], as_json: bool) -> Result<()> {
    let (job, stdin) = Job::from_document(document)?;
    spool
        .enqueue(&job, stdin.as_deref())
        .context("cannot spool")?;
    if as_json {
        return print_json(&json!({"jobId": job.id, "state": State::Queued}));
    }
    writeln!(io::stdout(), "accepted {}", job.id)?;
    warn_without_loop(spool);
    Ok(())
}

pub fn schedule_add(spool: &Spool, document: &[u8], as_json: bool) -> Result<()> {
    let schedule = Schedule::from_document(document)?;
    spool.add_schedule(&schedule)?;
    if as_json {
        return print_json(&json!({"scheduleId": schedule.id}));
    }
    writeln!(io::stdout(), "scheduled {}", schedule.id)?;
    warn_without_loop(spool);
    Ok(())
}

/// The work is already accepted: failing here would invite sending it again.
fn warn_without_loop(spool: &Spool) {
    if matches!(loop_running(spool), Ok(false)) {
        eprintln!("omq: the loop isn't running, so this waits: `omq install` starts it");
    }
}

pub fn loop_running(spool: &Spool) -> Result<bool> {
    Ok(files::append(&spool.loop_lock())?.try_lock().is_err())
}

// ---- jobs ------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct Filter {
    pub label: Option<String>,
    pub key: Option<String>,
    pub states: Vec<State>,
    pub since: Option<Timestamp>,
    pub limit: usize,
}

impl Filter {
    fn takes(&self, record: &Record) -> bool {
        let work = &record.job.work;
        let same =
            |wanted: &Option<String>, has: &Option<String>| wanted.is_none() || wanted == has;
        same(&self.label, &work.label)
            && same(&self.key, &work.concurrency_key)
            && (self.states.is_empty() || self.states.contains(&record.state()))
    }
}

/// Newest first. Finished jobs are read a day at a time, until enough match.
fn list(spool: &Spool, filter: &Filter) -> Result<Vec<Record>> {
    let mut records = Vec::new();
    let mut read = |place: Place, dir: &Path| -> Result<()> {
        for id in files::names(dir)? {
            let found = Found {
                place,
                dir: dir.join(id),
            };
            // One that moved on, or can't be read, doesn't hide the others.
            if let Ok(Some(record)) = Record::read(found)
                && filter.takes(&record)
            {
                records.push(record);
            }
        }
        Ok(())
    };
    read(Place::Queue, &spool.queue())?;
    read(Place::Run, &spool.run())?;
    drop(read);

    let oldest_day = filter
        .since
        .map(|since| since.strftime("%Y-%m-%d").to_string());
    for day in files::names(&spool.done())?.iter().rev() {
        if records.len() >= filter.limit || oldest_day.as_ref().is_some_and(|oldest| day < oldest) {
            break;
        }
        let dir = spool.done().join(day);
        for id in files::names(&dir)? {
            let found = Found {
                place: Place::Done,
                dir: dir.join(id),
            };
            if let Ok(Some(record)) = Record::read(found) {
                let recent = filter.since.is_none_or(|since| {
                    record
                        .status
                        .as_ref()
                        .is_none_or(|status| status.finished_at >= since)
                });
                if recent && filter.takes(&record) {
                    records.push(record);
                }
            }
        }
    }
    records.sort_by(|a, b| (b.job.created_at, &b.job.id).cmp(&(a.job.created_at, &a.job.id)));
    // A job can be read twice while it moves.
    records.dedup_by(|a, b| a.job.id == b.job.id);
    records.truncate(filter.limit);
    Ok(records)
}

fn job_json(record: &Record) -> Value {
    let work = &record.job.work;
    let status = record.status.as_ref();
    let started = status.map_or_else(
        || record.process.as_ref().map(|process| process.started_at),
        |status| status.started_at,
    );
    json!({
        "jobId": record.job.id,
        "state": record.state(),
        "label": work.label,
        "concurrencyKey": work.concurrency_key,
        "createdAt": record.job.created_at,
        "startedAt": started,
        "finishedAt": status.map(|status| status.finished_at),
        "origin": record.job.origin,
        "timeoutMs": work.timeout_ms,
        "outcome": status.map(|status| &status.outcome),
    })
}

fn output_json(path: &Path) -> Value {
    let bytes = fs::metadata(path).map_or(0, |meta| meta.len());
    json!({"path": path, "bytes": bytes})
}

pub fn ls(spool: &Spool, filter: &Filter, as_json: bool) -> Result<()> {
    let records = list(spool, filter)?;
    if as_json {
        let jobs: Vec<Value> = records.iter().map(job_json).collect();
        return print_json(&json!({"jobs": jobs}));
    }
    let mut out = io::stdout().lock();
    for record in &records {
        let work = &record.job.work;
        let code = record
            .status
            .as_ref()
            .map_or("-", |status| status.outcome.code.as_str());
        writeln!(
            out,
            "{}  {:<9}  {}  {}  {}",
            record.job.id,
            record.state().to_string(),
            local(record.job.created_at),
            name(work)?,
            code
        )?;
    }
    Ok(())
}

/// The label, quoted, or else the command on one short line.
fn name(work: &Work) -> Result<String> {
    const WIDTH: usize = 60;
    if let Some(label) = &work.label {
        return Ok(serde_json::to_string(label)?);
    }
    let program = Path::new(&work.command.executable).file_name();
    let mut line = program.unwrap_or_default().to_string_lossy().into_owned();
    for argument in &work.command.arguments {
        line.push(' ');
        line.push_str(argument);
    }
    let mut line = line.replace(char::is_control, " ");
    if let Some((cut, _)) = line.char_indices().nth(WIDTH) {
        line.truncate(cut);
        line.push('…');
    }
    Ok(line)
}

/// An instant for people: this host's time, to the second.
fn local(instant: Timestamp) -> String {
    instant
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn locate(spool: &Spool, id: &str) -> Result<Found> {
    check_job_id(id)?;
    spool
        .find(id)?
        .ok_or_else(|| NotFound(format!("job: {id}")).into())
}

fn record(spool: &Spool, id: &str) -> Result<Record> {
    // It may move between being found and being read.
    for _ in 0..5 {
        if let Some(record) = Record::read(locate(spool, id)?)? {
            return Ok(record);
        }
    }
    bail!("job {id} keeps moving; try again")
}

pub fn show(spool: &Spool, id: &str, as_json: bool) -> Result<()> {
    let record = record(spool, id)?;
    let mut value = job_json(&record);
    value["command"] = json!(record.job.work.command);
    // It came in as JSON text, so it is text.
    let stdin = fs::read_to_string(record.dir.join("stdin")).ok();
    value["stdinBytes"] = json!(stdin.as_ref().map(String::len));
    value["stdin"] = json!(stdin);
    value["output"] = json!({
        "stdout": output_json(&record.dir.join("out")),
        "stderr": output_json(&record.dir.join("err")),
    });
    if as_json {
        return print_json(&value);
    }
    writeln!(io::stdout(), "{}", serde_json::to_string_pretty(&value)?)?;
    Ok(())
}

pub fn cancel(spool: &Spool, id: &str) -> Result<()> {
    for _ in 0..5 {
        let record = record(spool, id)?;
        if record.status.is_some() || record.place == Place::Done {
            bail!("job {id} has already ended: {}", record.state());
        }
        // The request sits in the job's directory, so it moves along with it.
        // Durable once we say so.
        let asked = files::append(&record.dir.join("cancel"));
        match asked.and_then(|_| files::sync_dir(&record.dir)) {
            Ok(()) => {
                writeln!(io::stdout(), "cancel requested {id}")?;
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    bail!("job {id} keeps moving; try again")
}

// ---- output ----------------------------------------------------------------

struct Tail {
    name: &'static str,
    file: Option<File>,
}

impl Tail {
    /// Copies what is new. An open file is followed when its job moves.
    fn copy(&mut self, dir: &Path, to: &mut impl Write) -> Result<()> {
        if self.file.is_none() {
            self.file = match File::open(dir.join(self.name)) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                opened => Some(opened?),
            };
        }
        if let Some(file) = &mut self.file {
            io::copy(file, to)?;
            to.flush()?;
        }
        Ok(())
    }
}

pub fn logs(spool: &Spool, id: &str, follow: bool, only_err: bool) -> Result<()> {
    let mut out = Tail {
        name: "out",
        file: None,
    };
    let mut err = Tail {
        name: "err",
        file: None,
    };
    loop {
        let record = record(spool, id)?;
        // Asked first: what is copied next is then all there will be.
        let ended = record.status.is_some() || record.place == Place::Done;
        if only_err {
            err.copy(&record.dir, &mut io::stdout().lock())?;
        } else {
            out.copy(&record.dir, &mut io::stdout().lock())?;
            err.copy(&record.dir, &mut io::stderr().lock())?;
        }
        if ended || !follow {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(250));
    }
}

// ---- schedules -------------------------------------------------------------

struct ScheduleRecord {
    schedule: Schedule,
    state: ScheduleState,
}

fn read_schedules(spool: &Spool, dir: &Path) -> Result<Vec<Result<ScheduleRecord>>> {
    let names = files::names(dir)?;
    let mut records = Vec::new();
    for id in names.iter().filter_map(|name| name.strip_suffix(".json")) {
        let read = || -> Result<Option<ScheduleRecord>> {
            let file = dir.join(format!("{id}.json"));
            let schedule = files::read_json(&file).with_context(|| file.display().to_string())?;
            let Some(schedule) = schedule else {
                return Ok(None);
            };
            let file = dir.join(format!("{id}.state"));
            let state = files::read_json(&file).with_context(|| file.display().to_string())?;
            let mut state: ScheduleState = state.unwrap_or_default();
            // Asked for, so it won't fire again, though the loop hasn't moved it.
            if spool.schedule_remove(id).exists() {
                state.ended.get_or_insert(Ended::Removed);
            }
            Ok(Some(ScheduleRecord { schedule, state }))
        };
        if let Some(record) = read().with_context(|| format!("schedule {id}")).transpose() {
            records.push(record);
        }
    }
    Ok(records)
}

const fn schedule_status(state: &ScheduleState) -> &'static str {
    match state.ended {
        None => "enabled",
        Some(Ended::Completed) => "completed",
        Some(Ended::Removed) => "removed",
    }
}

fn schedule_json(record: &ScheduleRecord, hold: Option<ClockHold>) -> Value {
    let ScheduleRecord { schedule, state } = record;
    let work = &schedule.work;
    let mut value = json!({
        "scheduleId": schedule.id,
        "label": work.label,
        "status": schedule_status(state),
        "at": null,
        "cron": null,
        "timeZone": null,
        "concurrencyKey": work.concurrency_key,
        "timeoutMs": work.timeout_ms,
        "command": work.command,
        "createdAt": schedule.created_at,
        "frontier": null,
        "lastSkippedAt": state.last_skipped_at,
        "held": false,
    });
    match &schedule.when {
        When::Once { at } => {
            value["at"] = json!(at);
            value["held"] = json!(
                state.ended.is_none() && hold.is_some_and(|hold| hold.from < *at && *at <= hold.to)
            );
        }
        When::Cron {
            cron,
            time_zone,
            frontier,
        } => {
            value["cron"] = json!(cron);
            value["timeZone"] = json!(time_zone);
            value["frontier"] = json!(state.frontier.unwrap_or(*frontier));
        }
    }
    value
}

/// Lists what can be read and names the rest, whose label nobody knows. Then it
/// fails, or a script would take an incomplete list for a whole one.
pub fn schedules(
    spool: &Spool,
    all: bool,
    label: Option<&str>,
    as_json: bool,
) -> Result<ExitCode> {
    let hold = files::read_json(&spool.clock_hold())?;
    let mut read = read_schedules(spool, &spool.schedules())?;
    if all {
        read.extend(read_schedules(spool, &spool.schedules_done())?);
    }
    let mut code = ExitCode::SUCCESS;
    let mut records = Vec::new();
    for record in read {
        match record {
            Ok(record) => records.push(record),
            Err(error) => {
                eprintln!("omq: unreadable {error:#}");
                code = ExitCode::FAILURE;
            }
        }
    }
    records.retain(|record: &ScheduleRecord| {
        (all || record.state.ended.is_none())
            && label.is_none_or(|label| record.schedule.work.label.as_deref() == Some(label))
    });
    if as_json {
        let values: Vec<Value> = records
            .iter()
            .map(|record| schedule_json(record, hold))
            .collect();
        print_json(&json!({"schedules": values}))?;
        return Ok(code);
    }
    let mut out = io::stdout().lock();
    for ScheduleRecord { schedule, state } in &records {
        let when = match &schedule.when {
            When::Once { at } => local(*at),
            When::Cron {
                cron, time_zone, ..
            } => format!("{cron} ({time_zone})"),
        };
        writeln!(
            out,
            "{}  {:<9}  {}  {}",
            schedule.id,
            schedule_status(state),
            name(&schedule.work)?,
            when
        )?;
    }
    Ok(code)
}

pub fn export(spool: &Spool, id: &str) -> Result<()> {
    check_schedule_id(id)?;
    let ended = spool.schedules_done().join(format!("{id}.json"));
    let mut schedule: Option<Schedule> = files::read_json(&spool.schedule_file(id))?;
    if schedule.is_none() {
        schedule = files::read_json(&ended)?;
    }
    let schedule = schedule.ok_or_else(|| NotFound(format!("schedule: {id}")))?;
    writeln!(
        io::stdout(),
        "{}",
        serde_json::to_string_pretty(&schedule.into_document())?
    )?;
    Ok(())
}

pub fn unschedule(spool: &Spool, id: &str) -> Result<()> {
    check_schedule_id(id)?;
    if spool.schedule_file(id).exists() {
        files::append(&spool.schedule_remove(id))?;
        files::sync_dir(&spool.schedules())?;
    } else if !spool.schedules_done().join(format!("{id}.json")).exists() {
        return Err(NotFound(format!("schedule: {id}")).into());
    }
    writeln!(io::stdout(), "unscheduled {id}")?;
    Ok(())
}

// ---- health ----------------------------------------------------------------

pub fn ack_clock(spool: &Spool) -> Result<()> {
    if !spool.clock_hold().exists() {
        bail!("nothing is held");
    }
    files::append(&spool.clock_ack())?;
    writeln!(io::stdout(), "acknowledged")?;
    Ok(())
}

pub fn status(spool: &Spool, as_json: bool) -> Result<ExitCode> {
    let now = now();
    let mut problems = Vec::new();

    let loop_running = loop_running(spool)?;
    if !loop_running {
        problems.push("the loop isn't running".to_owned());
    }
    let age = |instant: Timestamp| now.duration_since(instant);
    let heartbeat_age = modified(&spool.heartbeat())?.map(age);
    if loop_running && heartbeat_age.is_none_or(|age| age > SignedDuration::from_secs(60)) {
        problems.push("the loop hasn't finished a tick in the last minute: see omq.log".to_owned());
    }

    let everything = Filter {
        limit: usize::MAX,
        since: Some(now - SignedDuration::from_hours(24)),
        ..Filter::default()
    };
    let recent = list(spool, &everything)?;
    let count = |state| {
        recent
            .iter()
            .filter(|record| record.state() == state)
            .count()
    };
    let (queued, running) = (count(State::Queued), count(State::Running));
    let oldest = recent
        .iter()
        .filter(|record| record.state() == State::Queued)
        .map(|record| age(record.job.created_at))
        .max();
    if running == 0 && oldest.is_some_and(|age| age > SignedDuration::from_secs(60)) {
        problems.push("jobs are waiting and none is running".to_owned());
    }

    let troubles: Option<Troubles> = files::read_json(&spool.troubles())?;
    problems.extend(troubles.into_iter().flat_map(|found| found.troubles));

    let bad = files::names(&spool.bad())?.len();
    if bad > 0 {
        problems.push(format!(
            "{bad} unreadable job(s) in {}",
            spool.bad().display()
        ));
    }
    for record in read_schedules(spool, &spool.schedules())? {
        if let Err(error) = record {
            problems.push(format!("unreadable {error:#}"));
        }
    }
    let hold: Option<ClockHold> = files::read_json(&spool.clock_hold())?;
    if let Some(hold) = hold {
        problems.push(format!(
            "the clock jumped from {} to {}: one-shots due inside wait for `omq ack-clock`",
            hold.from, hold.to
        ));
    }
    let free = free_bytes(spool.root())?;
    if free < MIN_FREE_BYTES {
        problems.push(format!("{} MiB free: no job starts", free / 1024 / 1024));
    }

    let healthy = problems.is_empty();
    let value = json!({
        "healthy": healthy,
        "problems": problems,
        "loopRunning": loop_running,
        "heartbeatAgeMs": heartbeat_age.map(|age| age.as_millis()),
        "queued": queued,
        "running": running,
        "oldestQueuedAgeMs": oldest.map(|age| age.as_millis()),
        "unknown24h": count(State::Unknown),
        "bad": bad,
        "clockHold": hold,
        "freeDiskBytes": free,
        "capacity": Config::load()?.capacity,
        "version": env!("CARGO_PKG_VERSION"),
    });
    if as_json {
        print_json(&value)?;
    } else {
        let mut out = io::stdout().lock();
        writeln!(
            out,
            "{}: {queued} queued, {running} running",
            if healthy { "healthy" } else { "unhealthy" }
        )?;
        for problem in &problems {
            writeln!(out, "- {problem}")?;
        }
        if !loop_running {
            writeln!(out, "`omq install` starts it")?;
        }
    }
    Ok(if healthy {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
