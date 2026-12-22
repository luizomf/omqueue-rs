//! `omq run`: the loop. Each tick works only from the state directory, so
//! starting again is all the recovery there is.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, TryLockError};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};
use std::{fmt, mem, thread};

use anyhow::{Context as _, Result, bail};
use jiff::{SignedDuration, Timestamp};
use rustix::process::{Pid, Signal};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::model::{
    Ended, Job, Origin, Outcome, Process, Schedule, ScheduleState, Status, VERSION, When,
    is_occurrence_of, minute, minute_before, now, occurrence_id, zone,
};
use crate::spool::Spool;
use crate::supervisor::{GRACE, check_environment, own_executable, remove_temporary_directory};
use crate::testing::crash_point;
use crate::{cron::Cron, files, log, process};

const TICK: Duration = Duration::from_secs(1);
const HEARTBEAT_EVERY: SignedDuration = SignedDuration::from_secs(10);
const PRUNE_EVERY: Duration = Duration::from_hours(1);
const KEEP_JOBS: SignedDuration = SignedDuration::from_hours(30 * 24);
const KEEP_SCHEDULES: SignedDuration = SignedDuration::from_hours(90 * 24);
const KEEP_TMP: Duration = Duration::from_hours(1);
/// A gap this long may be a wrong clock: one-shots due inside it wait.
const LONG_GAP: SignedDuration = SignedDuration::from_hours(7 * 24);
/// How far ahead of now a frontier may be before it is a wrong clock's.
const MAX_SKEW: SignedDuration = SignedDuration::from_hours(1);
const ORPHAN_LIMIT: Duration = Duration::from_hours(24);
pub const MIN_FREE_BYTES: u64 = 256 * 1024 * 1024;

/// `clock-hold`: one-shots due in (from, to] wait for `omq ack-clock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockHold {
    v: u32,
    pub from: Timestamp,
    pub to: Timestamp,
}

impl ClockHold {
    const fn new(from: Timestamp, to: Timestamp) -> Self {
        Self {
            v: VERSION,
            from,
            to,
        }
    }
}

/// `troubles`: what the loop couldn't do in its last tick, one line each.
#[derive(Serialize, Deserialize)]
pub struct Troubles {
    v: u32,
    pub troubles: BTreeSet<String>,
}

pub fn run(spool: &Spool) -> Result<()> {
    let lock = files::append(&spool.loop_lock())?;
    // `omq status` probes this lock for an instant, so one miss proves nothing.
    let mut tries = 0;
    while let Err(error) = lock.try_lock() {
        tries += 1;
        if tries == 20 {
            bail!("another loop is running here ({error})");
        }
        thread::sleep(Duration::from_millis(100));
    }
    let config = Config::load()?;
    check_environment()?;
    process::raise_open_files();
    log::line(
        spool,
        &format!(
            "loop {} started, capacity {}",
            env!("CARGO_PKG_VERSION"),
            config.capacity
        ),
    );
    let mut engine = Engine::new(spool.clone(), config.capacity)?;
    if let Err(error) = engine.log_finished_jobs() {
        log::line(spool, &format!("history.tsv: {error:#}"));
    }
    let mut last_error = String::new();
    loop {
        let begun = Instant::now();
        match engine.tick(now()) {
            Ok(()) => last_error.clear(),
            Err(error) => {
                // The same trouble every second is one line, not a full log.
                let error = format!("{error:#}");
                if error != last_error {
                    log::line(spool, &format!("tick failed: {error}"));
                    last_error = error;
                }
            }
        }
        thread::sleep(TICK.saturating_sub(begun.elapsed()));
    }
}

struct ActiveSchedule {
    schedule: Schedule,
    state: ScheduleState,
    rule: Rule,
}

enum Rule {
    Once(Timestamp),
    Cron {
        cron: Cron,
        zone: jiff::tz::TimeZone,
        /// Minutes up to this one are done; on disk only when one fired.
        frontier: Timestamp,
    },
}

/// A command whose supervisor died: when we first saw it, and the signals sent.
struct Orphan {
    since: Instant,
    checked: Instant,
    terminated: Option<Instant>,
}

pub struct Engine {
    spool: Spool,
    capacity: usize,
    executable: PathBuf,
    supervisors: Vec<Child>,
    /// Waiting and running jobs. `job.json` never changes, so it's read once.
    jobs: BTreeMap<String, Rc<Job>>,
    schedules: BTreeMap<String, ActiveSchedule>,
    orphans: HashMap<String, Orphan>,
    last_tick: Option<Timestamp>,
    last_heartbeat: Option<Timestamp>,
    last_prune: Option<Instant>,
    /// Trouble logged in the last tick and in this one: it's logged again only
    /// if it went away and came back.
    noted: BTreeSet<String>,
    noting: BTreeSet<String>,
    /// What `troubles` on disk says; `None` until this process wrote it.
    told: Option<BTreeSet<String>>,
    /// Waiting and running jobs whose spec can't be read now.
    unread: Vec<String>,
}

impl Engine {
    pub fn new(spool: Spool, capacity: usize) -> Result<Self> {
        Ok(Self {
            spool,
            capacity,
            executable: own_executable()?,
            supervisors: Vec::new(),
            jobs: BTreeMap::new(),
            schedules: BTreeMap::new(),
            orphans: HashMap::new(),
            last_tick: None,
            last_heartbeat: None,
            last_prune: None,
            noted: BTreeSet::new(),
            noting: BTreeSet::new(),
            told: None,
            unread: Vec::new(),
        })
    }

    pub fn tick(&mut self, now: Timestamp) -> Result<()> {
        self.noted = mem::take(&mut self.noting);
        // Collect ended supervisors, or they'd stay as zombies.
        self.supervisors
            .retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_)) | Err(_)));
        let held = self.watch_clock(now)?;
        self.load_jobs()?;
        // Before any dispatch: a schedule must see its jobs still waiting.
        self.account(now, held)?;
        self.reap()?;
        self.dispatch()?;
        self.housekeeping(now, held.is_some())
    }

    fn log(&self, message: &str) {
        log::line(&self.spool, message);
    }

    fn log_once(&mut self, message: &str) {
        if self.noting.insert(message.to_owned()) && !self.noted.contains(message) {
            self.log(message);
        }
    }

    // ---- clock ---------------------------------------------------------

    fn watch_clock(&mut self, now: Timestamp) -> Result<Option<ClockHold>> {
        let path = self.spool.clock_hold();
        let mut hold = match files::read_json(&path) {
            Ok(hold) => hold,
            Err(error) => {
                // What it held is lost, so whatever is due by now waits.
                let all = ClockHold::new(Timestamp::UNIX_EPOCH, now);
                files::replace_json(&self.spool.tmp(), &path, &all)?;
                self.log(&format!(
                    "clock-hold: {error}: every one-shot due by now waits for `omq ack-clock`"
                ));
                Some(all)
            }
        };
        // Before looking for a gap: an answer can't be to a later question.
        if self.spool.clock_ack().exists() {
            if hold.take().is_some() {
                remove(&path)?;
                self.log("clock hold released by `omq ack-clock`");
            }
            remove(&self.spool.clock_ack())?;
        }
        if hold.is_some_and(|hold| hold.to.duration_since(now) > MAX_SKEW) {
            remove(&path)?;
            hold = None;
            self.log("clock went back: hold dropped");
        }

        let last = match self.last_tick {
            Some(last) => Some(last),
            None => modified(&self.spool.heartbeat())?,
        };
        if let Some(last) = last.filter(|last| now.duration_since(*last) > LONG_GAP) {
            let from = hold.map_or(last, |hold| hold.from.min(last));
            let next = ClockHold::new(from, now);
            files::replace_json(&self.spool.tmp(), &path, &next)?;
            self.log(&format!(
                "clock jumped from {last} to {now}: one-shots due inside wait for `omq ack-clock`"
            ));
            hold = Some(next);
        }
        self.last_tick = Some(now);
        Ok(hold)
    }

    // ---- jobs on disk --------------------------------------------------

    /// Reads the specs of waiting and running jobs not known yet.
    fn load_jobs(&mut self) -> Result<()> {
        let mut known = BTreeMap::new();
        self.unread.clear();
        for place in [self.spool.run(), self.spool.queue()] {
            for id in files::names(&place)? {
                let dir = place.join(&id);
                let job = match self.jobs.get(&id) {
                    Some(job) => Ok(Rc::clone(job)),
                    None => read_job(&dir, &id).map(Rc::new),
                };
                match job {
                    Ok(job) => {
                        known.insert(id, job);
                    }
                    Err(error) => {
                        self.trouble(&dir, &id, &error);
                        if dir.exists() {
                            self.unread.push(id);
                        }
                    }
                }
            }
        }
        self.jobs = known;
        Ok(())
    }

    /// One job's trouble must not stop the others. If its files make no sense
    /// it goes to `bad/`, unless its supervisor lives; else a later tick
    /// tries again.
    fn trouble(&mut self, dir: &Path, id: &str, error: &anyhow::Error) {
        if is_damaged(error) && matches!(is_supervised(dir), Ok(false)) {
            match files::rename(dir, &free_name(&self.spool.bad(), id)) {
                Ok(()) => {
                    self.jobs.remove(id);
                    self.log(&format!("{id}: set aside in bad/: {error:#}"));
                }
                Err(why) => self.log_once(&format!("{id}: {error:#}; not set aside: {why}")),
            }
        } else {
            self.log_once(&format!("{id}: {error:#}"));
        }
    }

    // ---- schedules -----------------------------------------------------

    fn account(&mut self, now: Timestamp, held: Option<ClockHold>) -> Result<()> {
        let names = files::names(&self.spool.schedules())?;
        let present: HashSet<&str> = names
            .iter()
            .filter_map(|name| name.strip_suffix(".json"))
            .collect();
        self.schedules.retain(|id, _| present.contains(id.as_str()));
        for id in &present {
            if !self.schedules.contains_key(*id) {
                match self.load_schedule(id) {
                    Ok(active) => {
                        self.schedules.insert((*id).to_owned(), active);
                    }
                    Err(error) => {
                        self.log_once(&format!("schedule {id}: ignored: {error:#}"));
                    }
                }
            }
        }
        // Sorted, so jobs due in the same minute queue up the same way.
        for name in &names {
            let (id, done) = if let Some(id) = name.strip_suffix(".remove") {
                (id, self.end_schedule(id, Ended::Removed, now))
            } else if let Some(id) = name.strip_suffix(".json")
                && !names.contains(&format!("{id}.remove"))
            {
                (id, self.account_one(id, now, held))
            } else {
                continue;
            };
            // One that can't be dealt with now must not stop the others.
            if let Err(error) = done {
                self.log_once(&format!("schedule {id}: {error:#}"));
            }
        }
        Ok(())
    }

    fn load_schedule(&self, id: &str) -> Result<ActiveSchedule> {
        let schedule: Schedule =
            files::read_json(&self.spool.schedule_file(id))?.context("it went away")?;
        check_version(schedule.v)?;
        let state: ScheduleState =
            files::read_json(&self.spool.schedule_state(id))?.unwrap_or_default();
        let rule = match &schedule.when {
            When::Once { at } => Rule::Once(*at),
            When::Cron {
                cron,
                time_zone,
                frontier,
            } => Rule::Cron {
                cron: cron.parse().map_err(anyhow::Error::new)?,
                zone: zone(time_zone)?,
                frontier: state.frontier.unwrap_or(*frontier),
            },
        };
        Ok(ActiveSchedule {
            schedule,
            state,
            rule,
        })
    }

    fn account_one(&mut self, id: &str, now: Timestamp, held: Option<ClockHold>) -> Result<()> {
        let Some(active) = self.schedules.get_mut(id) else {
            return Ok(());
        };
        let current = minute(now);
        let (at, local_minute) = match &mut active.rule {
            Rule::Once(at) => {
                if *at > now || held.is_some_and(|hold| hold.from < *at && *at <= hold.to) {
                    return Ok(());
                }
                (*at, None)
            }
            Rule::Cron {
                cron,
                zone,
                frontier,
            } => {
                if frontier.duration_since(now) > MAX_SKEW {
                    let reset = minute_before(current);
                    let was = std::mem::replace(frontier, reset);
                    log::line(
                        &self.spool,
                        &format!("schedule {id}: accounted up to {was}, in the future: reset"),
                    );
                }
                if current <= *frontier {
                    return Ok(());
                }
                let Some(due) = cron.newest_due(zone, *frontier, current) else {
                    *frontier = current;
                    return Ok(());
                };
                (due.at, Some(due.local_minute))
            }
        };
        self.fire(id, at, local_minute, now)?;
        crash_point("schedule-before-state");
        let Some(active) = self.schedules.get_mut(id) else {
            return Ok(());
        };
        let Rule::Cron { frontier, .. } = &mut active.rule else {
            return self.end_schedule(id, Ended::Completed, now);
        };
        active.state.v = VERSION;
        active.state.frontier = Some(at);
        // Until this is written the occurrence isn't accounted for: a failure
        // comes back here next tick and finds its job already queued.
        files::replace_json(
            &self.spool.tmp(),
            &self.spool.schedule_state(id),
            &active.state,
        )?;
        *frontier = current;
        Ok(())
    }

    /// Queues the job of one occurrence, unless it exists or must be skipped.
    fn fire(
        &mut self,
        id: &str,
        at: Timestamp,
        local_minute: Option<String>,
        now: Timestamp,
    ) -> Result<()> {
        let job_id = occurrence_id(id, at);
        // It exists after a crash right here, or when the clock went back.
        if self.jobs.contains_key(&job_id) || self.spool.find_done(&job_id)?.is_some() {
            return Ok(());
        }
        // The id tells whose job it is also when its spec can't be read.
        let mut unfinished = self.jobs.keys().chain(&self.unread);
        if let Some(running) = unfinished.find(|job| is_occurrence_of(job, id)) {
            self.log(&format!(
                "schedule {id}: {at} skipped, {running} hasn't finished"
            ));
            if let Some(active) = self.schedules.get_mut(id) {
                active.state.last_skipped_at = Some(at);
            }
            return Ok(());
        }
        let Some(ActiveSchedule { schedule, .. }) = self.schedules.get(id) else {
            return Ok(());
        };
        let job = Job {
            v: VERSION,
            id: job_id.clone(),
            work: schedule.work.clone(),
            created_at: now,
            origin: Origin::Schedule {
                schedule_id: id.to_owned(),
                scheduled_at: at,
                local_minute,
                time_zone: match &schedule.when {
                    When::Once { .. } => None,
                    When::Cron { time_zone, .. } => Some(time_zone.clone()),
                },
                lateness_ms: i64::try_from(now.duration_since(at).as_millis()).unwrap_or(i64::MAX),
            },
        };
        self.spool.enqueue(&job, schedule.stdin.as_deref())?;
        self.jobs.insert(job_id, Rc::new(job));
        Ok(())
    }

    /// Moves a schedule to `schedules/done/`. Safe to repeat after a crash:
    /// the request to remove it goes last.
    fn end_schedule(&mut self, id: &str, ended: Ended, now: Timestamp) -> Result<()> {
        let file = self.spool.schedule_file(id);
        if file.exists() {
            // Only for the record by now, so a damaged one doesn't matter.
            let state = files::read_json::<ScheduleState>(&self.spool.schedule_state(id));
            let mut state = state.ok().flatten().unwrap_or_default();
            state.v = VERSION;
            state.ended = Some(ended);
            state.ended_at = Some(now);
            let done = self.spool.schedules_done();
            files::replace_json(&self.spool.tmp(), &done.join(format!("{id}.state")), &state)?;
            files::rename(&file, &done.join(format!("{id}.json")))?;
            self.log(&format!("schedule {id}: {ended:?}"));
        }
        remove(&self.spool.schedule_state(id))?;
        remove(&self.spool.schedule_remove(id))?;
        self.schedules.remove(id);
        Ok(())
    }

    // ---- running jobs --------------------------------------------------

    fn reap(&mut self) -> Result<()> {
        for id in files::names(&self.spool.run())? {
            if let Err(error) = self.reap_one(&id) {
                self.trouble(&self.spool.run().join(&id), &id, &error);
            }
        }
        Ok(())
    }

    fn reap_one(&mut self, id: &str) -> Result<()> {
        let dir = self.spool.run().join(id);
        // Also with a status: until its supervisor ends, the directory is its.
        if is_supervised(&dir)? {
            return Ok(());
        }
        if let Some(status) = files::read_json::<Status>(&dir.join("status.json"))? {
            return self.finish(id, &dir, &status);
        }
        let Some(process) = files::read_json::<Process>(&dir.join("pid"))? else {
            self.log(&format!(
                "{id}: its supervisor died before starting it: queued again"
            ));
            remove_temporary_directory(&self.spool, &dir);
            // Read again before the next try: it may be what stopped this one.
            self.jobs.remove(id);
            for leftover in ["tmpdir", "pid.new", "claim.lock"] {
                remove(&dir.join(leftover))?;
            }
            return Ok(files::rename(&dir, &self.spool.queue().join(id))?);
        };
        if let Some(outcome) = self.look_after(id, &dir, &process)? {
            self.log(&format!("{id}: {}", outcome.diagnostic));
            let status = outcome.into_status(Some(process.started_at), now());
            files::replace_json(&self.spool.tmp(), &dir.join("status.json"), &status)?;
            return self.finish(id, &dir, &status);
        }
        Ok(())
    }

    /// A command that started and lost its supervisor: `None` while it lives.
    fn look_after(&mut self, id: &str, dir: &Path, was: &Process) -> Result<Option<Outcome>> {
        if process::boot_id()? != was.boot_id {
            self.orphans.remove(id);
            return Ok(Some(Outcome::unknown(
                "host_reboot",
                "The host restarted while the command ran.",
            )));
        }
        let now = Instant::now();
        let orphan = self.orphans.entry(id.to_owned()).or_insert(Orphan {
            since: now,
            checked: now,
            terminated: None,
        });
        // Asking macOS for a start time runs `ps`, so not at every tick.
        if orphan.since != now && orphan.checked.elapsed() < Duration::from_secs(5) {
            return Ok(None);
        }
        orphan.checked = now;

        let pid = Pid::from_raw(was.pid).context("pid: not a process id")?;
        if process::start_time(pid)?.as_ref() != Some(&was.start_time) {
            self.orphans.remove(id);
            return Ok(Some(Outcome::unknown(
                "supervisor_lost",
                "The supervisor died, so how the command ended is unknown. Processes it started may remain.",
            )));
        }
        let limit = self
            .jobs
            .get(id)
            .and_then(|job| job.work.timeout_ms)
            .map_or(ORPHAN_LIMIT, Duration::from_millis);
        let stop = orphan.since.elapsed() >= limit || dir.join("cancel").exists();
        match orphan.terminated {
            None if stop => {
                process::signal_process(pid, Signal::TERM)?;
                orphan.terminated = Some(now);
            }
            Some(at) if at.elapsed() >= GRACE => process::signal_process(pid, Signal::KILL)?,
            _ => {}
        }
        Ok(None)
    }

    /// Moves a job with a status, and no supervisor, to `done/` and records it.
    fn finish(&mut self, id: &str, dir: &Path, status: &Status) -> Result<()> {
        // Its supervisor removes this, unless it died first.
        remove_temporary_directory(&self.spool, dir);
        let day = status.finished_at.strftime("%Y-%m-%d").to_string();
        let day_dir = self.spool.done().join(day);
        if !day_dir.exists() {
            files::create_dir(&day_dir)?;
            files::sync_dir(&self.spool.done())?;
        }
        let done = day_dir.join(id);
        files::rename(dir, &done)?;
        self.orphans.remove(id);
        crash_point("finish-before-history");
        let recorded = match self.jobs.remove(id) {
            Some(job) => self.record(&done, &job, status),
            None => read_job(&done, id).and_then(|job| self.record(&done, &job, status)),
        };
        // It has ended all the same: `log_finished_jobs` tries again.
        if let Err(error) = recorded {
            self.log(&format!("{id}: not in history.tsv yet: {error:#}"));
        }
        Ok(())
    }

    fn record(&self, done: &Path, job: &Job, status: &Status) -> Result<()> {
        let instant =
            |at: Option<Timestamp>| at.map_or_else(|| "-".to_owned(), |at| at.to_string());
        // JSON quoting keeps tabs and newlines out of the columns.
        let text = |text: Option<&str>| -> Result<String> {
            Ok(text.map_or_else(|| Ok("-".to_owned()), serde_json::to_string)?)
        };
        let line = [
            status.finished_at.to_string(),
            job.id.clone(),
            status.state.to_string(),
            status.outcome.code.clone(),
            status
                .outcome
                .exit_code
                .map_or_else(|| "-".to_owned(), |code| code.to_string()),
            job.created_at.to_string(),
            instant(status.started_at),
            job.origin.schedule_id().unwrap_or("-").to_owned(),
            text(job.work.concurrency_key.as_deref())?,
            text(job.work.label.as_deref())?,
        ]
        .join("\t");
        files::append(&self.spool.history())?.write_all(format!("{line}\n").as_bytes())?;
        files::truncate(&done.join("logged"))?;
        Ok(())
    }

    /// Records the jobs a crash or a failure left out of `history.tsv`.
    pub fn log_finished_jobs(&mut self) -> Result<()> {
        for day in files::names(&self.spool.done())? {
            let day = self.spool.done().join(day);
            for id in files::names(&day)? {
                let dir = day.join(&id);
                if dir.join("logged").exists() {
                    continue;
                }
                let record = || -> Result<()> {
                    let status = files::read_json::<Status>(&dir.join("status.json"))?;
                    let status = status.context(Senseless("no status.json"))?;
                    self.record(&dir, &read_job(&dir, &id)?, &status)
                };
                if let Err(error) = record() {
                    self.trouble(&dir, &id, &error);
                }
            }
        }
        Ok(())
    }

    // ---- waiting jobs --------------------------------------------------

    fn dispatch(&mut self) -> Result<()> {
        let running = files::names(&self.spool.run())?;
        let mut busy: HashSet<String> = running
            .iter()
            .filter_map(|id| self.jobs.get(id)?.work.concurrency_key.clone())
            .collect();
        // One we couldn't read may hold any key.
        let unknown = running.iter().any(|id| !self.jobs.contains_key(id));
        let mut free = self.capacity.saturating_sub(running.len());

        let waiting = files::names(&self.spool.queue())?;
        if waiting.is_empty() {
            return Ok(());
        }
        let low_disk = free_bytes(self.spool.root())? < MIN_FREE_BYTES;
        for id in waiting {
            // One that arrived after `load_jobs` waits for the next tick.
            let Some(job) = self.jobs.get(&id).cloned() else {
                continue;
            };
            let dir = self.spool.queue().join(&id);
            if dir.join("cancel").exists() {
                let status =
                    Outcome::cancelled("Cancelled before it started.").into_status(None, now());
                let ended =
                    files::replace_json(&self.spool.tmp(), &dir.join("status.json"), &status)
                        .map_err(anyhow::Error::from)
                        .and_then(|()| self.finish(&id, &dir, &status));
                if let Err(error) = ended {
                    self.trouble(&dir, &id, &error);
                }
                continue;
            }
            let key = job.work.concurrency_key.as_ref();
            if low_disk || free == 0 || key.is_some_and(|key| unknown || busy.contains(key)) {
                continue;
            }
            self.claim(&id)
                .with_context(|| format!("job {id}: cannot start"))?;
            busy.extend(key.cloned());
            free -= 1;
        }
        Ok(())
    }

    fn claim(&mut self, id: &str) -> Result<()> {
        let dir = self.spool.run().join(id);
        files::rename(&self.spool.queue().join(id), &dir)?;
        crash_point("claim-after-rename");
        let lock = files::truncate(&dir.join("claim.lock"))?;
        lock.try_lock().context("claim.lock")?;
        crash_point("claim-after-lock");
        // The lock is the supervisor's standard input: it holds from here to
        // the supervisor's end, and no command inherits it.
        let child = Command::new(&self.executable)
            .args(["supervise", id])
            .stdin(Stdio::from(lock))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot start its supervisor")?;
        self.supervisors.push(child);
        crash_point("claim-after-spawn");
        Ok(())
    }

    // ---- housekeeping --------------------------------------------------

    /// Keeps `troubles` as this tick found them, for `omq status`: the loop goes
    /// on past them, so its heartbeat doesn't tell.
    fn tell_troubles(&mut self) -> Result<()> {
        if self.told.as_ref() == Some(&self.noting) {
            return Ok(());
        }
        let path = self.spool.troubles();
        if self.noting.is_empty() {
            remove(&path)?;
        } else {
            let troubles = Troubles {
                v: VERSION,
                troubles: self.noting.clone(),
            };
            files::replace_json(&self.spool.tmp(), &path, &troubles)?;
        }
        self.told = Some(self.noting.clone());
        Ok(())
    }

    fn housekeeping(&mut self, now: Timestamp, held: bool) -> Result<()> {
        // Before the heartbeat: if this fails, a missing one tells.
        self.tell_troubles()?;
        // By the wall clock, which its reader compares: an `Instant` stops while
        // the host sleeps, and the first job after it would see an old one.
        if self
            .last_heartbeat
            .is_none_or(|last| now.duration_since(last).abs() >= HEARTBEAT_EVERY)
        {
            // This tick's clock, which the next start compares with its own.
            files::truncate(&self.spool.heartbeat())?.set_modified(system_time(now))?;
            self.last_heartbeat = Some(now);
        }
        // Not while the clock is in doubt: it says what is old.
        if !held
            && self
                .last_prune
                .is_none_or(|last| last.elapsed() >= PRUNE_EVERY)
        {
            self.last_prune = Some(Instant::now());
            log::rotate(&self.spool);
            self.log_finished_jobs()?;
            self.prune(now)?;
        }
        Ok(())
    }

    fn prune(&self, now: Timestamp) -> Result<()> {
        let oldest = (now - KEEP_JOBS).strftime("%Y-%m-%d").to_string();
        for day in files::names(&self.spool.done())? {
            if day < oldest {
                fs::remove_dir_all(self.spool.done().join(day))?;
            }
        }
        self.prune_schedules(now)?;
        for name in files::names(&self.spool.tmp())? {
            let path = self.spool.tmp().join(name);
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue; // Its writer has just moved it.
            };
            if meta.modified()?.elapsed().is_ok_and(|age| age > KEEP_TMP) {
                if meta.is_dir() {
                    fs::remove_dir_all(&path)?;
                } else {
                    remove(&path)?;
                }
            }
        }
        Ok(())
    }

    /// Ended schedules go 90 days after they ended or, for a one-shot removed
    /// early, after its instant: until then its label shows it was dealt with.
    fn prune_schedules(&self, now: Timestamp) -> Result<()> {
        let done = self.spool.schedules_done();
        for name in files::names(&done)? {
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            let path = done.join(&name);
            let state = files::read_json::<ScheduleState>(&done.join(format!("{id}.state")));
            let state = state.ok().flatten().unwrap_or_default();
            let Some(ended) = state
                .ended_at
                .map_or_else(|| modified(&path), |at| Ok(Some(at)))?
            else {
                continue;
            };
            let schedule = files::read_json::<Schedule>(&path).ok().flatten();
            let last = match schedule.map(|schedule| schedule.when) {
                Some(When::Once { at }) => ended.max(at),
                _ => ended,
            };
            if now.duration_since(last) > KEEP_SCHEDULES {
                remove(&path.with_extension("state"))?;
                remove(&path)?;
            }
        }
        Ok(())
    }
}

fn check_version(v: u32) -> Result<()> {
    if v > VERSION {
        bail!("written by a newer omq (format {v})");
    }
    Ok(())
}

fn read_job(dir: &Path, id: &str) -> Result<Job> {
    let job = files::read_json::<Job>(&dir.join("job.json"))?;
    let job = job.context(Senseless("no job.json"))?;
    check_version(job.v)?;
    if job.id != id {
        bail!(Senseless("job.json names another job"));
    }
    Ok(job)
}

/// Whether a job's supervisor lives: it holds this lock until it ends.
fn is_supervised(dir: &Path) -> io::Result<bool> {
    let lock = match File::open(dir.join("claim.lock")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        opened => opened?,
    };
    // Closing the descriptor frees the lock, if this got it.
    match lock.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Files that can be read and don't belong together.
#[derive(Debug)]
struct Senseless(&'static str);

impl fmt::Display for Senseless {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Senseless {}

fn system_time(instant: Timestamp) -> SystemTime {
    let since_epoch = instant.duration_since(Timestamp::UNIX_EPOCH);
    Duration::try_from(since_epoch).map_or(SystemTime::UNIX_EPOCH, |duration| {
        SystemTime::UNIX_EPOCH + duration
    })
}

/// A file that was read and makes no sense, unlike one that can't be read now.
fn is_damaged(error: &anyhow::Error) -> bool {
    error.is::<Senseless>()
        || error.chain().any(|cause| {
            cause.is::<serde_json::Error>()
                || cause.downcast_ref::<io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData
                            | io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::NotADirectory
                    )
                })
        })
}

/// `dir/name`, or `dir/name.N` when taken.
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let mut path = dir.join(name);
    let mut n = 0_u32;
    while path.exists() {
        n += 1;
        path = dir.join(format!("{name}.{n}"));
    }
    path
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

pub fn modified(path: &Path) -> Result<Option<Timestamp>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta.modified()?.try_into()?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn free_bytes(path: &Path) -> Result<u64> {
    let stat = rustix::fs::statvfs(path)?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[cfg(test)]
mod tests;
