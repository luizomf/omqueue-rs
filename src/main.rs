//! `omq`: a small durable job queue and scheduler for one user on one host.
//! The behaviour is in `docs/spec.md`.

mod commands;
mod compose;
mod config;
mod cron;
mod engine;
mod files;
mod log;
mod model;
mod process;
mod spool;
mod supervisor;
mod testing;
mod units;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use jiff::SignedDuration;

use crate::compose::{Options, Times, duration};
use crate::model::{Invalid, NotFound, State, now};
use crate::spool::Spool;

const EXAMPLES: &str = "\
Examples:
  omq install                                    start it, now and at every login
  omq submit -- echo hello                       run a command as soon as it can
  omq schedule-add --cron '0 9 * * 1-5' -- CMD   run it at 9:00, Monday to Friday
  omq schedule-add --at '2027-01-31 18:00' -- CMD
  omq ls                                         jobs, newest first
  omq logs ID                                    what a job printed";

#[derive(Parser)]
#[command(
    name = "omq",
    version,
    about = "A small durable job queue and scheduler",
    after_help = EXAMPLES
)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Run the loop that starts jobs and fires schedules (what the service does)
    Run,
    /// Queue a job: a command after --, or a document
    Submit {
        /// A job document (docs/spec.md), or - to read it from standard input
        #[arg(conflicts_with_all = ["command", "Options"])]
        file: Option<String>,
        #[command(flatten)]
        options: Options,
        /// Answer in JSON
        #[arg(long)]
        json: bool,
    },
    /// Queue a command at a set time, once or repeatedly
    ScheduleAdd {
        /// A schedule document (docs/spec.md), or - to read it from standard input
        #[arg(conflicts_with_all = ["command", "Options", "Times"])]
        file: Option<String>,
        #[command(flatten)]
        times: Times,
        #[command(flatten)]
        options: Options,
        /// Answer in JSON
        #[arg(long)]
        json: bool,
    },
    /// List jobs, newest first
    #[command(visible_alias = "list")]
    Ls {
        /// Only this label
        #[arg(long)]
        label: Option<String>,
        /// Only this concurrency key
        #[arg(long)]
        key: Option<String>,
        /// Only these states, separated by commas
        #[arg(long, value_delimiter = ',')]
        state: Vec<State>,
        /// Only jobs unfinished or finished in this time, such as 90m or 2d
        #[arg(long, value_parser = duration)]
        since: Option<SignedDuration>,
        /// At most this many
        #[arg(long, default_value_t = 25)]
        limit: usize,
        /// Answer in JSON
        #[arg(long)]
        json: bool,
    },
    /// Show one job
    Show {
        id: String,
        /// On one line
        #[arg(long)]
        json: bool,
    },
    /// Print a job's output, each stream to its own
    Logs {
        id: String,
        /// Follow it until the job ends
        #[arg(short, long)]
        follow: bool,
        /// Only standard error, on standard output
        #[arg(long)]
        err: bool,
    },
    /// Ask a waiting or running job to stop
    Cancel { id: String },
    /// List schedules
    Schedules {
        /// Also the completed and removed ones
        #[arg(long)]
        all: bool,
        /// Only this label
        #[arg(long)]
        label: Option<String>,
        /// Answer in JSON
        #[arg(long)]
        json: bool,
    },
    /// Print a schedule's document
    Export { id: String },
    /// Remove a schedule; its jobs stay
    Unschedule { id: String },
    /// Say whether the queue works; exits 1 when it doesn't
    Status {
        /// Answer in JSON
        #[arg(long)]
        json: bool,
    },
    /// Release the one-shots held after a long clock gap
    AckClock,
    /// Copy this program to ~/.local/bin and start its service; again to upgrade
    Install,
    /// Stop and remove the service; jobs and schedules stay
    Uninstall,
    #[command(hide = true)]
    Supervise { id: String },
    #[command(hide = true)]
    ExecJob { dir: PathBuf },
}

fn main() -> ExitCode {
    let action = Cli::parse().command;
    match act(action) {
        Ok(code) => code,
        Err(error) => {
            // A closed pipe (`omq ls | head`) is the reader's choice.
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::BrokenPipe)
            {
                return ExitCode::SUCCESS;
            }
            eprintln!("omq: {error:#}");
            ExitCode::from(match () {
                () if error.is::<Invalid>() => 2,
                () if error.is::<NotFound>() => 3,
                () => 1,
            })
        }
    }
}

fn act(action: Action) -> Result<ExitCode> {
    // It gets the job's directory and environment, nothing more.
    if let Action::ExecJob { dir } = action {
        supervisor::exec_job(&dir)?;
        return Ok(ExitCode::SUCCESS);
    }
    let spool = Spool::open()?;
    match action {
        Action::Run => engine::run(&spool)?,
        Action::Submit {
            file,
            options,
            json,
        } => {
            let document = match file {
                Some(file) => commands::read_document(&file)?,
                None => serde_json::to_vec(&options.document()?)?,
            };
            commands::submit(&spool, &document, json)?;
        }
        Action::ScheduleAdd {
            file,
            times,
            options,
            json,
        } => {
            let document = if let Some(file) = file {
                commands::read_document(&file)?
            } else {
                let mut document = options.document()?;
                times.add_to(&mut document)?;
                serde_json::to_vec(&document)?
            };
            commands::schedule_add(&spool, &document, json)?;
        }
        Action::Ls {
            label,
            key,
            state,
            since,
            limit,
            json,
        } => {
            let filter = commands::Filter {
                label,
                key,
                states: state,
                since: since.map(|since| now() - since),
                limit,
            };
            commands::ls(&spool, &filter, json)?;
        }
        Action::Show { id, json } => commands::show(&spool, &id, json)?,
        Action::Logs { id, follow, err } => commands::logs(&spool, &id, follow, err)?,
        Action::Cancel { id } => commands::cancel(&spool, &id)?,
        Action::Schedules { all, label, json } => {
            return commands::schedules(&spool, all, label.as_deref(), json);
        }
        Action::Export { id } => commands::export(&spool, &id)?,
        Action::Unschedule { id } => commands::unschedule(&spool, &id)?,
        Action::Status { json } => return commands::status(&spool, json),
        Action::AckClock => commands::ack_clock(&spool)?,
        Action::Install => units::install(&spool)?,
        Action::Uninstall => units::uninstall(&spool)?,
        Action::Supervise { id } => supervisor::supervise(&spool, &id)?,
        Action::ExecJob { .. } => unreachable!("handled above"),
    }
    Ok(ExitCode::SUCCESS)
}
