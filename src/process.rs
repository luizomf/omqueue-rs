//! Who a process is, and signals that can only reach the right one.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, io};

use anyhow::{Context as _, Result, bail};
use rustix::io::Errno;
use rustix::process::{
    Pid, Resource, Rlimit, Signal, getrlimit, kill_process, kill_process_group, setrlimit,
    test_kill_process_group,
};

/// Changes at every boot, and only then.
pub fn boot_id() -> Result<String> {
    #[cfg(debug_assertions)]
    if let Ok(id) = std::env::var("OMQ_TEST_BOOT_ID") {
        return Ok(id);
    }
    if cfg!(target_os = "linux") {
        let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").context("boot id")?;
        return Ok(id.trim().to_owned());
    }
    // `kern.boottime` moves with the clock; the session's UUID doesn't.
    output("/usr/sbin/sysctl", &["-n", "kern.bootsessionuuid"])?.context("boot id: empty answer")
}

/// When a process started, in the system's own words; `None` if it's gone.
/// With the pid, it names one process: a reused pid has another start time.
pub fn start_time(pid: Pid) -> Result<Option<String>> {
    if cfg!(target_os = "linux") {
        let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(error) if gone(&error) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        // The name in parentheses may hold anything: count fields after it.
        let (_, fields) = stat.rsplit_once(')').context("unreadable /proc stat")?;
        let fields: Vec<&str> = fields.split_whitespace().collect();
        if is_dead(&fields) {
            return Ok(None);
        }
        // `starttime` is field 22; the first here, the state, is field 3.
        let started = fields.get(19).context("unreadable /proc stat")?;
        return Ok(Some((*started).to_owned()));
    }
    let id = pid.to_string();
    let Some(line) = output("/bin/ps", &["-o", "stat=,lstart=", "-p", &id])? else {
        return Ok(None);
    };
    let (state, started) = line
        .split_once(char::is_whitespace)
        .context("unreadable ps line")?;
    Ok((!state.starts_with('Z')).then(|| started.trim().to_owned()))
}

/// Linux: whether these fields of `/proc/PID/stat`, from the state on, are a
/// dead process's. It shows as a zombie from the moment its main thread ends,
/// also while others work, so the number of threads (field 20) tells. None is a
/// passing state: it is being reaped, or another thread takes over by `exec`.
fn is_dead(fields: &[&str]) -> bool {
    matches!(fields, ["Z" | "X", ..]) && fields.get(17) == Some(&"1")
}

fn gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || error.raw_os_error() == Some(Errno::SRCH.raw_os_error())
}

/// What a command prints, trimmed; `None` when that is nothing.
fn output(program: &str, arguments: &[&str]) -> Result<Option<String>> {
    let output = Command::new(program)
        .args(arguments)
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    let text = String::from_utf8(output.stdout).with_context(|| format!("{program}: not text"))?;
    let text = text.trim();
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

/// Tells when the last process of a group has ended.
pub struct Group {
    id: Pid,
    looked: Instant,
    seemed_empty: bool,
}

impl Group {
    /// How often to look at the members, which costs more than a signal.
    const LOOK_EVERY: Duration = Duration::from_secs(5);

    pub fn new(id: Pid) -> Self {
        Self {
            id,
            looked: Instant::now(),
            seemed_empty: false,
        }
    }

    pub fn has_ended(&mut self) -> bool {
        // Only `ESRCH` says so: `EPERM` means a member that isn't ours to
        // signal, or a zombie on macOS.
        if test_kill_process_group(self.id) == Err(Errno::SRCH) {
            return true;
        }
        // Zombies count as members, and one whose parent left the group and
        // never waits for it may stay for days.
        if !self.seemed_empty && self.looked.elapsed() < Self::LOOK_EVERY {
            return false;
        }
        self.looked = Instant::now();
        let empty = only_zombies(self.id).unwrap_or(false);
        // A member may fork and end while we look, so look twice.
        let ended = empty && self.seemed_empty;
        self.seemed_empty = empty;
        ended
    }

    /// The same, looking now and however recently it last did: a signal can't
    /// tell, since zombies take it (Linux) or refuse it as a living one may
    /// (macOS). In doubt, no.
    pub fn has_ended_by_now(&self) -> bool {
        let empty = || {
            test_kill_process_group(self.id) == Err(Errno::SRCH)
                || only_zombies(self.id).unwrap_or(false)
        };
        empty() && empty()
    }
}

/// Whether all a group has left is zombies. In doubt, no: a process that can't
/// be read may be a member, and so may one that can't even be seen.
fn only_zombies(group: Pid) -> Result<bool> {
    let group = group.to_string();
    let mut seen = false;
    if cfg!(target_os = "linux") {
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let is_process = |name: &str| name.bytes().all(|byte| byte.is_ascii_digit());
            if !entry.file_name().to_str().is_some_and(is_process) {
                continue;
            }
            let stat = match fs::read_to_string(entry.path().join("stat")) {
                Err(error) if gone(&error) => continue,
                stat => stat?,
            };
            let (_, fields) = stat.rsplit_once(')').context("unreadable /proc stat")?;
            let fields: Vec<&str> = fields.split_whitespace().collect();
            // The state, the parent, the group.
            if fields.get(2) == Some(&group.as_str()) {
                if !is_dead(&fields) {
                    return Ok(false);
                }
                seen = true;
            }
        }
        return Ok(seen);
    }
    let all = output("/bin/ps", &["-axo", "pgid=,stat="])?.context("ps lists no process")?;
    for line in all.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some(&group) {
            if !fields.next().is_some_and(|state| state.starts_with('Z')) {
                return Ok(false);
            }
            seen = true;
        }
    }
    Ok(seen)
}

/// Signals a group; false if nobody was left in it.
pub fn signal_group(group: Pid, signal: Signal) -> bool {
    kill_process_group(group, signal) != Err(Errno::SRCH)
}

/// Signals one process whose identity the caller has just checked.
pub fn signal_process(pid: Pid, signal: Signal) -> Result<()> {
    match kill_process(pid, signal) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => bail!("cannot signal process {pid}: {error}"),
    }
}

pub fn signal_name(signal: i32) -> String {
    let name = match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        8 => "SIGFPE",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        // The rest have different numbers on Linux and macOS.
        _ if signal == Signal::BUS.as_raw() => "SIGBUS",
        _ if signal == Signal::USR1.as_raw() => "SIGUSR1",
        _ if signal == Signal::USR2.as_raw() => "SIGUSR2",
        _ if signal == Signal::XCPU.as_raw() => "SIGXCPU",
        _ if signal == Signal::XFSZ.as_raw() => "SIGXFSZ",
        _ => return format!("signal {signal}"),
    };
    name.to_owned()
}

/// Lets jobs open as many files as this user may. They inherit the limit, and
/// service managers start us with a low one: 1024 on Linux, 256 on macOS.
pub fn raise_open_files() {
    let limit = getrlimit(Resource::Nofile);
    let most = limit.maximum.unwrap_or(u64::MAX);
    // macOS refuses more than its own maximum, whatever the limit says.
    for wanted in [1 << 20, 1 << 16, 10_240].map(|count: u64| count.min(most)) {
        if limit.current.is_none_or(|current| current >= wanted) {
            return;
        }
        let raised = Rlimit {
            current: Some(wanted),
            maximum: limit.maximum,
        };
        if setrlimit(Resource::Nofile, raised).is_ok() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_keeps_its_start_time_and_a_dead_one_has_none() {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = Pid::from_child(&child);
        let first = start_time(pid).unwrap().unwrap();
        assert_eq!(start_time(pid).unwrap(), Some(first));

        child.kill().unwrap();
        // Dead but not reaped: a zombie runs nothing.
        while start_time(pid).unwrap().is_some() {
            std::thread::yield_now();
        }
        child.wait().unwrap();
        assert_eq!(start_time(pid).unwrap(), None);
    }

    #[test]
    fn a_process_lives_while_any_of_its_threads_does() {
        use std::io::Read as _;
        use std::os::unix::process::CommandExt as _;

        // Its main thread ends; the other one says so and stays.
        let source = r#"
            #include <pthread.h>
            #include <unistd.h>
            static void *stay(void *first) {
                pthread_join(*(pthread_t *)first, 0);
                write(1, "!", 1);
                sleep(60);
                return 0;
            }
            int main(void) {
                static pthread_t first, other;
                first = pthread_self();
                pthread_create(&other, 0, stay, &first);
                pthread_exit(0);
            }"#;
        let dir = tempfile::tempdir().unwrap();
        let (file, program) = (dir.path().join("stay.c"), dir.path().join("stay"));
        fs::write(&file, source).unwrap();
        // Rust links with `cc`, so whoever runs this has it.
        let mut compiler = Command::new("cc");
        compiler.arg("-pthread").arg("-o").arg(&program).arg(&file);
        assert!(compiler.status().unwrap().success());

        let mut child = Command::new(&program)
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = [0];
        let mut out = child.stdout.take().unwrap();
        out.read_exact(&mut said).unwrap();
        let pid = Pid::from_child(&child);
        // The kernel may take a moment more to show it.
        while cfg!(target_os = "linux")
            && !fs::read_to_string(format!("/proc/{pid}/stat"))
                .unwrap()
                .contains(") Z ")
        {
            std::thread::yield_now();
        }
        let (started, empty) = (start_time(pid), only_zombies(pid));
        child.kill().unwrap();
        // Dead with every thread, and not reaped yet.
        while start_time(pid).unwrap().is_some() {
            std::thread::yield_now();
        }
        assert!(only_zombies(pid).unwrap());
        child.wait().unwrap();

        assert!(started.unwrap().is_some(), "it looked dead");
        assert!(!empty.unwrap(), "its group looked empty");
    }

    #[test]
    fn the_boot_id_is_stable() {
        assert_eq!(boot_id().unwrap(), boot_id().unwrap());
    }
}
