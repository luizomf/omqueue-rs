//! Documents written from a command line: `omq submit -- echo hello`.

use std::env;
use std::path::{Path, PathBuf, absolute};

use anyhow::{Context as _, Result};
use jiff::civil::DateTime;
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use rustix::fs::{Access, access};
use serde_json::{Value, json};

use crate::model::{Invalid, minute, now, zone};

/// What a job is besides its command.
#[derive(clap::Args)]
pub struct Options {
    /// A name to find it by
    #[arg(long, requires = "command")]
    label: Option<String>,
    /// Jobs with the same key run one at a time
    #[arg(long, requires = "command")]
    key: Option<String>,
    /// Stop it after this long, such as 90s, 10m or 2h
    #[arg(long, value_name = "DURATION", value_parser = duration, requires = "command")]
    timeout: Option<SignedDuration>,
    /// Where it runs [default: this directory]
    #[arg(long, requires = "command")]
    dir: Option<PathBuf>,
    /// The command and its arguments
    #[arg(last = true, required_unless_present = "file")]
    command: Vec<String>,
}

/// When a schedule fires.
#[derive(clap::Args)]
pub struct Times {
    /// Every time this matches: minute, hour, day, month, weekday
    #[arg(long, value_name = "EXPRESSION", requires = "command")]
    #[arg(required_unless_present_any = ["file", "at"], conflicts_with = "at")]
    cron: Option<String>,
    /// The time zone of --cron or --at, such as Europe/Lisbon [default: this host's]
    #[arg(long, value_name = "ZONE", requires = "command")]
    tz: Option<String>,
    /// Once, at this local time, such as "2027-01-31 18:00"
    #[arg(long, value_name = "TIME", requires = "command")]
    at: Option<String>,
}

pub fn duration(text: &str) -> Result<SignedDuration, String> {
    let wrong = || "expected a number and s, m, h or d, such as 90m".to_owned();
    let unit = text.chars().last().ok_or_else(wrong)?;
    let seconds = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        _ => return Err(wrong()),
    };
    let amount: u32 = text[..text.len() - 1].parse().map_err(|_| wrong())?;
    Ok(SignedDuration::from_secs(i64::from(amount) * seconds))
}

impl Options {
    pub fn document(&self) -> Result<Value> {
        let (program, arguments) = self
            .command
            .split_first()
            .ok_or_else(|| Invalid("no command after --".to_owned()))?;
        let here = env::current_dir().context("cannot tell the current directory")?;
        let dir = self
            .dir
            .as_ref()
            .map_or_else(|| here.clone(), |dir| here.join(dir));
        if !dir.is_dir() {
            return Err(Invalid(format!("no such directory: {}", dir.display())).into());
        }
        let search = env::var_os("PATH").unwrap_or_default();
        let executable = find(program, &here, env::split_paths(&search)).ok_or_else(|| {
            Invalid(format!(
                "no program `{program}` here or in your PATH; for a line of shell, use: sh -c '…'"
            ))
        })?;
        let mut document = json!({
            "command": {
                "executable": text(&executable)?,
                "arguments": arguments,
                "workingDirectory": text(&dir)?,
            },
        });
        for (name, value) in [
            ("label", json!(self.label)),
            ("concurrencyKey", json!(self.key)),
            (
                "timeoutMs",
                json!(self.timeout.map(|limit| limit.as_millis())),
            ),
        ] {
            if !value.is_null() {
                document[name] = value;
            }
        }
        Ok(document)
    }
}

impl Times {
    pub fn add_to(&self, document: &mut Value) -> Result<()> {
        if let Some(at) = &self.at {
            let zone = match &self.tz {
                Some(name) => zone(name)?,
                None => TimeZone::system(),
            };
            document["at"] = json!(instant(at, &zone, now())?);
        }
        if let Some(cron) = &self.cron {
            document["cron"] = json!(cron);
            document["timeZone"] =
                json!(self.tz.clone().or_else(system_zone).ok_or_else(|| {
                    Invalid("cannot tell this host's time zone: name one with --tz".to_owned())
                })?);
        }
        Ok(())
    }
}

/// Documents are JSON, so a path in them is Unicode.
fn text(path: &Path) -> Result<&str, Invalid> {
    path.to_str()
        .ok_or_else(|| Invalid(format!("not a UTF-8 path: {}", path.display())))
}

/// A host that sets no zone keeps UTC.
fn system_zone() -> Option<String> {
    let zone = TimeZone::system();
    if zone == TimeZone::UTC || zone.is_unknown() {
        return Some("UTC".to_owned());
    }
    zone.iana_name().map(str::to_owned)
}

/// The program a shell would run for this word.
fn find(program: &str, here: &Path, search: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    let runs = |file: &PathBuf| file.is_file() && access(file, Access::EXEC_OK).is_ok();
    if program.contains('/') {
        return absolute(here.join(program)).ok().filter(runs);
    }
    search
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(runs)
}

/// A local time, or an instant with its own offset, as a whole minute to come.
fn instant(text: &str, zone: &TimeZone, now: Timestamp) -> Result<Timestamp, Invalid> {
    let wrong = |why: &str| Invalid(format!("--at {text}: {why}"));
    let at = text
        .parse::<Timestamp>()
        .or_else(|_| {
            text.parse::<DateTime>()
                .and_then(|local| zone.to_timestamp(local))
        })
        .map_err(|_| wrong("expected a time such as \"2027-01-31 18:00\""))?;
    if minute(at) != at {
        return Err(wrong("must be a whole minute"));
    }
    // The minute under way still counts: it runs at once.
    if at < minute(now) {
        return Err(wrong("is in the past"));
    }
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_local_unless_it_says_otherwise() {
        let zone = TimeZone::get("America/Sao_Paulo").unwrap();
        let now = "2027-01-31T12:00:20Z".parse().unwrap();
        let read = |text: &str| instant(text, &zone, now).map(|at| at.to_string());
        for (text, wanted) in [
            ("2027-01-31 18:00", "2027-01-31T21:00:00Z"),
            ("2027-01-31T18:00:00", "2027-01-31T21:00:00Z"),
            ("2027-01-31T18:00:00Z", "2027-01-31T18:00:00Z"),
            ("2027-01-31T18:00+02:00", "2027-01-31T16:00:00Z"),
            ("2027-01-31 09:00", "2027-01-31T12:00:00Z"),
        ] {
            assert_eq!(read(text).unwrap(), wanted, "{text}");
        }
        for text in ["18h", "2027-01-31 18:00:30", "2027-01-31 08:00", ""] {
            assert!(read(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_path_that_json_cannot_hold_is_refused() {
        use std::os::unix::ffi::OsStrExt as _;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/bad\xffdir"));
        assert!(text(path).is_err());
        assert_eq!(text(Path::new("/olá")).unwrap(), "/olá");
    }

    #[test]
    fn a_program_is_found_as_a_shell_would() {
        let dir = tempfile::tempdir().unwrap();
        let find = |program: &str| {
            let search = ["relative", "/nowhere", "/bin"].map(PathBuf::from);
            find(program, dir.path(), search.into_iter())
        };
        assert_eq!(find("sh"), Some("/bin/sh".into()));
        assert_eq!(find("/bin/sh"), Some("/bin/sh".into()));
        std::fs::write(dir.path().join("notes"), "").unwrap();
        std::fs::copy("/bin/sh", dir.path().join("tool")).unwrap();
        assert_eq!(find("./tool"), Some(dir.path().join("tool")));
        for program in ["tool", "./notes", "./absent", "/", "no such", ""] {
            assert_eq!(find(program), None, "{program}");
        }
    }
}
