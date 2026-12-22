//! One process per running job: starts its command, waits for the whole
//! process group, writes how it ended.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{env, thread};

use anyhow::{Context as _, Result};
use rustix::process::{Pid, Signal, setsid};

use crate::model::{Job, Outcome, Process, VERSION, now};
use crate::spool::Spool;
use crate::testing::crash_point;
use crate::{files, log, process};

/// From SIGTERM to SIGKILL, and from SIGKILL to giving up.
pub const GRACE: Duration = Duration::from_secs(10);
const MAX_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
const PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
const TMP: &str = "/tmp";
const TMP_PREFIX: &str = "omq-";
const START_FAILED: &str = "start-failed";
const START_FAILED_CODE: i32 = 127;

/// This program, also after an upgrade replaced its file.
pub fn own_executable() -> Result<PathBuf> {
    if cfg!(target_os = "linux") {
        return Ok(PathBuf::from("/proc/self/exe"));
    }
    env::current_exe().context("cannot find my own executable")
}

/// Makes a job's private temporary directory and notes it in the job's own, so
/// whoever finishes the job can remove it. The name is random, since another
/// queue here may run the same job id, and short, since macOS limits a Unix
/// socket's path to 104 bytes.
fn make_temporary_directory(dir: &Path) -> Result<PathBuf> {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let tmp = Path::new(TMP).join(format!("{TMP_PREFIX}{}", &id[20..]));
    let note = dir.join("tmpdir");
    files::truncate(&note)?.write_all(tmp.as_os_str().as_bytes())?;
    if let Err(error) = DirBuilder::new().mode(0o700).create(&tmp) {
        fs::remove_file(&note)?; // It names nothing of ours.
        return Err(error).with_context(|| format!("cannot create {}", tmp.display()));
    }
    Ok(tmp)
}

/// Removes the temporary directory noted in a job's own. Best effort.
pub fn remove_temporary_directory(spool: &Spool, dir: &Path) {
    let Ok(noted) = fs::read_to_string(dir.join("tmpdir")) else {
        return;
    };
    let tmp = Path::new(&noted);
    // Nothing else, whatever the file says.
    let ours = tmp.parent() == Some(Path::new(TMP))
        && tmp
            .file_name()
            .is_some_and(|name| name.as_bytes().starts_with(TMP_PREFIX.as_bytes()));
    if !ours {
        return;
    }
    match fs::remove_dir_all(tmp) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            log::line(spool, &format!("cannot remove {noted}: {error}"));
        }
        _ => {}
    }
}

/// `omq supervise ID`. Standard input is the job's locked `claim.lock`: it
/// stays open, and locked, until this process ends.
pub fn supervise(spool: &Spool, id: &str) -> Result<()> {
    // Our own session: a signal to the loop's group or terminal isn't for us.
    // It fails only for a group leader, which the loop never makes of us.
    let _ = setsid();
    let dir = spool.run().join(id);
    let job: Job = files::read_json(&dir.join("job.json"))?.context("job.json is missing")?;

    let mut started_at = None;
    let outcome = if dir.join("cancel").exists() {
        Outcome::cancelled("Cancelled before it started.")
    } else {
        match start(&job, &dir) {
            Ok(running) => {
                started_at = Some(running.process.started_at);
                running.wait(&job, &dir)?
            }
            Err(error) => Outcome::new(
                "COMMAND_START_FAILED",
                format!("Could not start the command: {error:#}"),
            ),
        }
    };
    crash_point("supervisor-before-status");
    let status = outcome.into_status(started_at, now());
    // The result exists only here, so a full disk makes it wait, not vanish.
    while let Err(error) = files::replace_json(&spool.tmp(), &dir.join("status.json"), &status) {
        log::line(spool, &format!("{id}: cannot write its status: {error}"));
        thread::sleep(Duration::from_secs(5));
    }
    // The loop moves the job only once we are gone, and with us the lock.
    remove_temporary_directory(spool, &dir);
    Ok(())
}

struct Running {
    process: Process,
    group: Pid,
    exit: Receiver<io::Result<ExitStatus>>,
}

fn start(job: &Job, dir: &Path) -> Result<Running> {
    let tmp = make_temporary_directory(dir)?;
    let mut child = Command::new(own_executable()?)
        .arg("exec-job")
        .arg(dir)
        .env_clear()
        .envs(environment(&job.id, &tmp)?)
        .stdin(Stdio::piped())
        .stdout(files::truncate(&dir.join("out"))?)
        .stderr(files::truncate(&dir.join("err"))?)
        .process_group(0)
        .spawn()
        .context("cannot start exec-job")?;
    crash_point("supervisor-before-pid");

    // Any error from here on drops the pipe, and exec-job leaves without
    // having run anything.
    let recorded = record(&child, dir);
    let process = match recorded {
        Ok(process) => process,
        Err(error) => {
            drop(child.stdin.take());
            let _ = child.wait();
            return Err(error);
        }
    };
    crash_point("supervisor-before-go");
    let group = Pid::from_child(&child);
    if let Some(mut pipe) = child.stdin.take() {
        // A failure means exec-job is gone; waiting for it tells how.
        let _ = pipe.write_all(b"!");
    }
    crash_point("supervisor-after-go");

    let (sender, exit) = mpsc::channel();
    thread::spawn(move || sender.send(child.wait()));
    Ok(Running {
        process,
        group,
        exit,
    })
}

fn record(child: &Child, dir: &Path) -> Result<Process> {
    let pid = Pid::from_child(child);
    let process = Process {
        v: VERSION,
        pid: pid.as_raw_nonzero().get(),
        start_time: process::start_time(pid)?.context("exec-job left at once")?,
        boot_id: process::boot_id()?,
        started_at: now(),
    };
    files::create(&dir.join("pid.new"), &files::json(&process)?)?;
    files::rename(&dir.join("pid.new"), &dir.join("pid"))?;
    Ok(process)
}

fn environment(job_id: &str, tmp: &Path) -> Result<Vec<(&'static str, OsString)>> {
    let mut variables = vec![
        ("PATH", PATH.into()),
        ("TMPDIR", tmp.into()),
        ("TMP", tmp.into()),
        ("TEMP", tmp.into()),
        ("OMQ_JOB_ID", job_id.into()),
        ("OMQUEUE_JOB_ID", job_id.into()),
    ];
    variables.extend(identity()?);
    if let Some(instance) = env::var_os("OMQ_INSTANCE") {
        variables.push(("OMQ_INSTANCE", instance));
    }
    Ok(variables)
}

/// Who the job runs as, in the variables programs expect.
fn identity() -> Result<Vec<(&'static str, OsString)>> {
    ["HOME", "USER", "LOGNAME"]
        .into_iter()
        .map(|name| {
            let value = env::var_os(name).with_context(|| format!("{name} is not set"))?;
            Ok((name, value))
        })
        .collect()
}

/// Lets the loop refuse to start where every job would fail.
pub fn check_environment() -> Result<()> {
    identity().map(drop)
}

/// `omq exec-job DIR`: becomes the job's command once told to.
pub fn exec_job(dir: &Path) -> Result<()> {
    let mut go = [0];
    if rustix::io::read(rustix::stdio::stdin(), &mut go)? == 0 {
        return Ok(()); // The supervisor died before recording us.
    }
    let error = become_command(dir);
    // Standard error is the job's; the supervisor reads this file.
    files::create(&dir.join(START_FAILED), format!("{error:#}").as_bytes())?;
    std::process::exit(START_FAILED_CODE)
}

/// Returns only if it fails.
fn become_command(dir: &Path) -> anyhow::Error {
    let prepare = || -> Result<Command> {
        let job: Job = files::read_json(&dir.join("job.json"))?.context("job.json is missing")?;
        let input = match File::open(dir.join("stdin")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => File::open("/dev/null")?,
            opened => opened?,
        };
        rustix::stdio::dup2_stdin(&input)?;
        let command = job.work.command;
        env::set_current_dir(&command.working_directory)
            .with_context(|| format!("cannot enter {}", command.working_directory))?;
        let mut ready = Command::new(&command.executable);
        ready.args(&command.arguments);
        Ok(ready)
    };
    match prepare() {
        Ok(mut command) => {
            let error = command.exec();
            anyhow::Error::new(error).context(format!(
                "cannot execute {}",
                command.get_program().display()
            ))
        }
        Err(error) => error,
    }
}

/// Why the supervisor is ending the group, and how far it got.
struct Stop {
    outcome: Outcome,
    signalled: Instant,
    killed: bool,
}

impl Running {
    fn wait(self, job: &Job, dir: &Path) -> Result<Outcome> {
        let begun = Instant::now();
        let limit = job.work.timeout_ms.map(Duration::from_millis);
        let mut exit = None;
        let mut group = process::Group::new(self.group);
        let mut stop: Option<Stop> = None;
        let mut pause = Duration::from_millis(5);
        loop {
            if exit.is_none() {
                exit = self.next_exit(limit.map(|limit| limit.saturating_sub(begun.elapsed())))?;
            } else {
                // The group outlived its first process: look less and less often.
                thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_secs(1));
            }
            if let Some(status) = exit
                && group.has_ended()
            {
                return Ok(match stop {
                    Some(stop) => stop.outcome,
                    None => natural(status, dir),
                });
            }
            match &mut stop {
                None => {
                    if let Some(outcome) = reason_to_stop(dir, limit, begun.elapsed()) {
                        // It ended before the signal, so its own result stands.
                        if let Some(status) = exit
                            && group.has_ended_by_now()
                        {
                            return Ok(natural(status, dir));
                        }
                        // Nobody left to signal: the command's own end stands.
                        if process::signal_group(self.group, Signal::TERM) {
                            pause = Duration::from_millis(5);
                            stop = Some(Stop {
                                outcome,
                                signalled: Instant::now(),
                                killed: false,
                            });
                        }
                    }
                }
                Some(stop) if stop.signalled.elapsed() < GRACE => {}
                Some(stop) if !stop.killed => {
                    process::signal_group(self.group, Signal::KILL);
                    stop.killed = true;
                    stop.signalled = Instant::now();
                }
                Some(stop) => {
                    return Ok(Outcome::unknown(
                        "termination_unconfirmed",
                        format!("A process survived SIGKILL after {}.", stop.outcome.code),
                    ));
                }
            }
        }
    }

    /// Waits up to a second, or until the time limit, for the first process.
    fn next_exit(&self, left: Option<Duration>) -> Result<Option<ExitStatus>> {
        let second = Duration::from_secs(1);
        let wait = match left {
            Some(left) if !left.is_zero() => left.min(second),
            _ => second,
        };
        match self.exit.recv_timeout(wait) {
            Ok(status) => Ok(Some(status?)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(error @ RecvTimeoutError::Disconnected) => Err(error.into()),
        }
    }
}

fn reason_to_stop(dir: &Path, limit: Option<Duration>, elapsed: Duration) -> Option<Outcome> {
    if dir.join("cancel").exists() {
        return Some(Outcome::cancelled("Cancelled while running."));
    }
    if let Some(limit) = limit.filter(|limit| elapsed >= *limit) {
        return Some(Outcome::new(
            "EXECUTION_TIMED_OUT",
            format!("Stopped after its {} ms limit.", limit.as_millis()),
        ));
    }
    let size = |name| fs::metadata(dir.join(name)).map_or(0, |meta| meta.len());
    (size("out") + size("err") > MAX_OUTPUT_BYTES).then(|| {
        Outcome::new(
            "OUTPUT_LIMIT_EXCEEDED",
            format!("Stopped after writing over {MAX_OUTPUT_BYTES} bytes."),
        )
    })
}

fn natural(status: ExitStatus, dir: &Path) -> Outcome {
    if status.code() == Some(START_FAILED_CODE)
        && let Ok(why) = fs::read_to_string(dir.join(START_FAILED))
    {
        return Outcome::new(
            "COMMAND_START_FAILED",
            format!("Could not start the command: {why}"),
        );
    }
    let mut outcome = match (status.code(), status.signal()) {
        (Some(0), _) => Outcome::new("COMMAND_SUCCEEDED", "Command exited successfully."),
        (Some(code), _) => Outcome::new(
            "COMMAND_EXITED_NONZERO",
            format!("Command exited with status {code}."),
        ),
        (None, signal) => {
            let name = process::signal_name(signal.unwrap_or_default());
            Outcome {
                exit_signal: Some(name.clone()),
                ..Outcome::new(
                    "COMMAND_TERMINATED_BY_SIGNAL",
                    format!("Command was terminated by {name}."),
                )
            }
        }
    };
    outcome.exit_code = status.code();
    outcome
}
