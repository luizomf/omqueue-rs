//! The state directory: where everything is and how it gets there.

use std::io;
use std::path::{Path, PathBuf};
use std::{env, fs, thread, time::Duration};

use anyhow::{Context as _, Result, bail};

use crate::files;
use crate::model::{
    Invalid, Job, Process, Schedule, State, Status, When, check_schedule_id, occurrence_id,
};

/// The queue this process works on: `None` is the everyday one.
pub fn instance() -> Result<Option<String>> {
    match env::var("OMQ_INSTANCE") {
        Ok(name) if name.is_empty() => Ok(None),
        Ok(name) => {
            check_schedule_id(&name).map_err(|_| {
                Invalid("OMQ_INSTANCE must be letters, digits, `_` or `-`".to_owned())
            })?;
            Ok(Some(name))
        }
        Err(_) => Ok(None),
    }
}

/// `omq`, or `omq-NAME` for an instance: its directories and units.
pub fn instance_name() -> Result<String> {
    Ok(instance()?.map_or_else(|| "omq".to_owned(), |name| format!("omq-{name}")))
}

pub fn home() -> Result<PathBuf> {
    let home = env::var_os("HOME").context("HOME is not set")?;
    let home = PathBuf::from(home);
    if !home.is_absolute() {
        bail!("HOME is not an absolute path");
    }
    Ok(home)
}

/// An XDG base directory: the variable when absolute, else its default.
pub fn xdg(variable: &str, default: &str) -> Result<PathBuf> {
    match env::var_os(variable).map(PathBuf::from) {
        Some(path) if path.is_absolute() => Ok(path),
        _ => Ok(home()?.join(default)),
    }
}

#[derive(Clone, Debug)]
pub struct Spool {
    root: PathBuf,
}

/// Where a job is, and its directory.
#[derive(Clone, Debug)]
pub struct Found {
    pub place: Place,
    pub dir: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Queue,
    Run,
    Done,
}

impl Spool {
    pub fn open() -> Result<Self> {
        let root = xdg("XDG_STATE_HOME", ".local/state")?.join(instance_name()?);
        Self::at(root)
    }

    pub fn at(root: PathBuf) -> Result<Self> {
        let spool = Self { root };
        for dir in [
            spool.tmp(),
            spool.queue(),
            spool.run(),
            spool.done(),
            spool.bad(),
            spool.schedules_done(),
        ] {
            files::create_dir(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        Ok(spool)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }
    pub fn queue(&self) -> PathBuf {
        self.root.join("queue")
    }
    pub fn run(&self) -> PathBuf {
        self.root.join("run")
    }
    pub fn done(&self) -> PathBuf {
        self.root.join("done")
    }
    pub fn bad(&self) -> PathBuf {
        self.root.join("bad")
    }
    pub fn schedules(&self) -> PathBuf {
        self.root.join("schedules")
    }
    pub fn schedules_done(&self) -> PathBuf {
        self.root.join("schedules/done")
    }
    pub fn history(&self) -> PathBuf {
        self.root.join("history.tsv")
    }
    pub fn clock_hold(&self) -> PathBuf {
        self.root.join("clock-hold")
    }
    /// The request `omq ack-clock` leaves.
    pub fn clock_ack(&self) -> PathBuf {
        self.root.join("clock-hold.ack")
    }
    pub fn troubles(&self) -> PathBuf {
        self.root.join("troubles")
    }
    pub fn heartbeat(&self) -> PathBuf {
        self.root.join("heartbeat")
    }
    pub fn loop_lock(&self) -> PathBuf {
        self.root.join("loop.lock")
    }
    pub fn log(&self) -> PathBuf {
        self.root.join("omq.log")
    }

    /// Puts a job in the queue. When this returns, the job is durable.
    pub fn enqueue(&self, job: &Job, stdin: Option<&str>) -> io::Result<()> {
        let building = self.tmp().join(&job.id);
        let result = Self::build(&building, job, stdin)
            .and_then(|()| files::rename(&building, &self.queue().join(&job.id)));
        if result.is_err() {
            // Best effort: the loop also sweeps old temporary files.
            let _ = fs::remove_dir_all(&building);
        }
        result
    }

    fn build(dir: &Path, job: &Job, stdin: Option<&str>) -> io::Result<()> {
        match fs::remove_dir_all(dir) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => files::create_dir(dir)?,
        }
        files::create(&dir.join("job.json"), &files::json(job)?)?;
        if let Some(text) = stdin {
            files::create(&dir.join("stdin"), text.as_bytes())?;
        }
        files::sync_dir(dir)
    }

    /// Adds a schedule. When this returns, it is durable.
    pub fn add_schedule(&self, schedule: &Schedule) -> Result<()> {
        // It would end without a word: one occurrence is one job, forever.
        if let When::Once { at } = schedule.when
            && self.find(&occurrence_id(&schedule.id, at))?.is_some()
        {
            let id = &schedule.id;
            return Err(Invalid(format!("schedule {id} already ran at {at}")).into());
        }
        let path = self.schedule_file(&schedule.id);
        let tmp = self.tmp().join(uuid::Uuid::now_v7().to_string());
        files::create(&tmp, &files::json(schedule)?)?;
        // A link, unlike a rename, fails when the name is taken.
        let linked = fs::hard_link(&tmp, &path);
        let _ = fs::remove_file(&tmp);
        match linked {
            Ok(()) => Ok(files::sync_dir(&self.schedules())?),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(Invalid(format!("schedule {} already exists", schedule.id)).into())
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn schedule_file(&self, id: &str) -> PathBuf {
        self.schedules().join(format!("{id}.json"))
    }
    pub fn schedule_state(&self, id: &str) -> PathBuf {
        self.schedules().join(format!("{id}.state"))
    }
    pub fn schedule_remove(&self, id: &str) -> PathBuf {
        self.schedules().join(format!("{id}.remove"))
    }

    /// Finds a job wherever it is.
    pub fn find(&self, id: &str) -> io::Result<Option<Found>> {
        // A job moves forward while we look, so a miss gets a second look.
        for attempt in 0..3 {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(20));
            }
            for (place, dir) in [
                (Place::Queue, self.queue().join(id)),
                (Place::Run, self.run().join(id)),
            ] {
                if dir.try_exists()? {
                    return Ok(Some(Found { place, dir }));
                }
            }
            if let Some(dir) = self.find_done(id)? {
                return Ok(Some(Found {
                    place: Place::Done,
                    dir,
                }));
            }
        }
        Ok(None)
    }

    pub fn find_done(&self, id: &str) -> io::Result<Option<PathBuf>> {
        for day in files::names(&self.done())?.iter().rev() {
            let dir = self.done().join(day).join(id);
            if dir.try_exists()? {
                return Ok(Some(dir));
            }
        }
        Ok(None)
    }
}

/// A job's files, read together.
pub struct Record {
    pub job: Job,
    pub process: Option<Process>,
    pub status: Option<Status>,
    pub place: Place,
    pub dir: PathBuf,
}

impl Record {
    /// Reads a job's directory; `None` if it moved away meanwhile.
    pub fn read(found: Found) -> io::Result<Option<Self>> {
        let Found { place, dir } = found;
        let Some(job) = files::read_json(&dir.join("job.json"))? else {
            return Ok(None);
        };
        Ok(Some(Self {
            job,
            process: files::read_json(&dir.join("pid"))?,
            status: files::read_json(&dir.join("status.json"))?,
            place,
            dir,
        }))
    }

    pub const fn state(&self) -> State {
        match (&self.status, self.place) {
            (Some(status), _) => status.state,
            (None, Place::Queue) => State::Queued,
            (None, Place::Run) => State::Running,
            // `done/` always has a status; say so if it doesn't.
            (None, Place::Done) => State::Unknown,
        }
    }
}
