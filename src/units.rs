//! `omq install` and `omq uninstall`: the unit that keeps the loop running.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;
use std::{env, fs, thread};

use anyhow::{Context, Result, bail};

use crate::commands::loop_running;
use crate::files;
use crate::spool::{Spool, home, instance, instance_name, xdg};

/// Copies this binary to `~/.local/bin/omq`, writes the unit and (re)starts
/// the loop. Running it again is the upgrade: jobs keep running.
pub fn install(spool: &Spool) -> Result<()> {
    let binary = home()?.join(".local/bin/omq");
    if cfg!(target_os = "linux") {
        systemd::reachable()?;
    }
    copy_self(&binary)?;
    if cfg!(target_os = "macos") {
        launchd::install(spool, &binary)?;
    } else {
        systemd::install(&binary)?;
    }
    report(spool, &binary)
}

/// Says what is there now, and what is left to do.
fn report(spool: &Spool, binary: &Path) -> Result<()> {
    let mut started = false;
    for _ in 0..50 {
        started = loop_running(spool)?;
        if started {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let mut lines = vec![if started {
        format!(
            "omq {} is running from {}",
            env!("CARGO_PKG_VERSION"),
            binary.display()
        )
    } else {
        format!(
            "{} is installed, but its loop hasn't started yet: look at `omq status`",
            binary.display()
        )
    }];
    if cfg!(target_os = "macos") {
        lines.push("It runs while you are logged in, and starts again at your next login.".into());
    } else if systemd::lingers() {
        lines.push("It starts at boot.".into());
    } else {
        lines.push(
            "It stops when you log out. To keep it running, and start it at boot:\n  \
             sudo loginctl enable-linger \"$USER\""
                .into(),
        );
    }
    let on_path = env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|dir| Some(&*dir) == binary.parent()));
    if !on_path {
        lines.push(
            "~/.local/bin isn't in your PATH. Add this to your shell's startup file:\n  \
             export PATH=\"$HOME/.local/bin:$PATH\""
                .into(),
        );
    }
    writeln!(io::stdout(), "{}", lines.join("\n"))?;
    Ok(())
}

/// Stops the loop and removes its unit. The queue and the binary stay.
pub fn uninstall(spool: &Spool) -> Result<()> {
    if cfg!(target_os = "macos") {
        launchd::uninstall()?;
    } else {
        systemd::uninstall()?;
    }
    writeln!(
        io::stdout(),
        "The service is gone. Jobs, schedules and output are still in {}:\n\
         `omq install` picks them up again; delete that and ~/.local/bin/omq to be rid of it all.",
        spool.root().display()
    )?;
    Ok(())
}

/// A rename, never a write in place: macOS kills a process whose binary
/// changes under it, and Linux refuses to write to one that is running.
fn copy_self(binary: &Path) -> Result<()> {
    let own = env::current_exe().context("cannot find my own executable")?;
    if fs::canonicalize(&own).ok() == fs::canonicalize(binary).ok() {
        return Ok(());
    }
    if cfg!(target_os = "macos") {
        signature::check(&own, binary)?;
    }
    let dir = binary.parent().context("no directory for the binary")?;
    fs::create_dir_all(dir)?;
    let new = dir.join(".omq.new");
    fs::copy(&own, &new).with_context(|| format!("cannot write {}", new.display()))?;
    fs::File::open(&new)?.sync_all()?;
    Ok(files::rename(&new, binary)?)
}

fn run(program: &str, arguments: &[&str]) -> Result<Output> {
    Command::new(program)
        .args(arguments)
        .output()
        .with_context(|| format!("cannot run {program}"))
}

fn check(program: &str, arguments: &[&str]) -> Result<()> {
    let output = run(program, arguments)?;
    if !output.status.success() {
        bail!(
            "{program} {}: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// macOS ties the privacy permissions of every job (files in Desktop, network
/// volumes) to the program launchd started, which is us, by its signature.
mod signature {
    use super::{Path, Result, bail, run};

    /// The rule a program must meet to count as this one; `None` when that is
    /// its exact bytes, as in a build nobody signed.
    fn requirement(program: &Path) -> Result<Option<String>> {
        let output = run(
            "/usr/bin/codesign",
            &[
                "--display",
                "--requirements",
                "-",
                &program.to_string_lossy(),
            ],
        )?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        Ok(text
            .lines()
            .find_map(|line| line.trim_start_matches("# ").strip_prefix("designated => "))
            .filter(|rule| !rule.starts_with("cdhash "))
            .map(str::to_owned))
    }

    /// Refuses to replace a signed program with one macOS takes for another:
    /// its permissions would be gone, and jobs would hang on dialogs.
    pub(super) fn check(new: &Path, installed: &Path) -> Result<()> {
        if !installed.exists() {
            return Ok(());
        }
        let Some(rule) = requirement(installed)? else {
            return Ok(());
        };
        let output = run(
            "/usr/bin/codesign",
            &["--verify", &format!("-R={rule}"), &new.to_string_lossy()],
        )?;
        if !output.status.success() {
            bail!(
                "{} isn't signed as the installed omq, so jobs would lose their macOS \
                 permissions: sign it the same way, with scripts/sign-mac if that made the \
                 signature ({rule})",
                new.display()
            );
        }
        Ok(())
    }
}

mod systemd {
    use super::{
        Context as _, Path, PathBuf, Result, check, fs, instance, instance_name, run, xdg,
    };

    /// Before anything is written: a host may have no systemd, and a session
    /// opened by `su` or `sudo` has no user manager.
    pub(super) fn reachable() -> Result<()> {
        check("systemctl", &["--user", "daemon-reload"]).context(
            "no systemd user session here: log in as yourself (not with su or sudo), or have \
             whatever starts your services keep `omq run` running",
        )
    }

    /// Whether this user's services run without a login.
    pub(super) fn lingers() -> bool {
        let user = rustix::process::getuid().as_raw().to_string();
        run("loginctl", &["show-user", &user, "--property=Linger"])
            .is_ok_and(|output| output.stdout.starts_with(b"Linger=yes"))
    }

    fn file() -> Result<PathBuf> {
        Ok(xdg("XDG_CONFIG_HOME", ".config")?
            .join("systemd/user")
            .join(format!("{}.service", instance_name()?)))
    }

    /// `%` and quotes mean something to systemd.
    pub(super) fn quoted(text: &str) -> String {
        let escaped = text
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%");
        format!("\"{escaped}\"")
    }

    pub(super) fn unit(binary: &Path, instance: Option<&str>) -> String {
        let binary = quoted(&binary.to_string_lossy());
        let environment = instance.map_or_else(String::new, |name| {
            format!("Environment={}\n", quoted(&format!("OMQ_INSTANCE={name}")))
        });
        // KillMode=process: stopping the loop must not stop the jobs.
        format!(
            "[Unit]\n\
             Description=omq job queue\n\
             StartLimitIntervalSec=0\n\
             \n\
             [Service]\n\
             Type=simple\n\
             {environment}\
             ExecStart={binary} run\n\
             Restart=always\n\
             RestartSec=2\n\
             KillMode=process\n\
             OOMPolicy=continue\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n"
        )
    }

    pub(super) fn install(binary: &Path) -> Result<()> {
        let file = file()?;
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&file, unit(binary, instance()?.as_deref()))?;
        let name = format!("{}.service", instance_name()?);
        check("systemctl", &["--user", "daemon-reload"])?;
        check("systemctl", &["--user", "enable", &name])?;
        check("systemctl", &["--user", "restart", &name])
    }

    pub(super) fn uninstall() -> Result<()> {
        let file = file()?;
        if !file.exists() {
            return Ok(());
        }
        let name = format!("{}.service", instance_name()?);
        check("systemctl", &["--user", "disable", "--now", &name])?;
        fs::remove_file(file)?;
        check("systemctl", &["--user", "daemon-reload"])
    }
}

mod launchd {
    use super::{
        Command, Context, Duration, Path, PathBuf, Result, Spool, bail, check, fs, home, instance,
        run, thread,
    };

    fn label() -> Result<String> {
        Ok(instance()?.map_or_else(
            || "com.omqueue.omq".to_owned(),
            |name| format!("com.omqueue.omq.{name}"),
        ))
    }

    fn file() -> Result<PathBuf> {
        Ok(home()?
            .join("Library/LaunchAgents")
            .join(format!("{}.plist", label()?)))
    }

    fn domain() -> String {
        format!("gui/{}", rustix::process::getuid().as_raw())
    }

    fn escaped(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    pub(super) fn plist(label: &str, binary: &str, errors: &str, instance: Option<&str>) -> String {
        let environment = instance.map_or_else(String::new, |name| {
            format!(
                "  <key>EnvironmentVariables</key>\n  <dict>\n    \
                 <key>OMQ_INSTANCE</key>\n    <string>{}</string>\n  </dict>\n",
                escaped(name)
            )
        });
        // AbandonProcessGroup: stopping the loop must not stop the jobs.
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
    <string>run</string>
  </array>
{environment}  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>5</integer>
  <key>ProcessType</key>
  <string>Standard</string>
  <key>AbandonProcessGroup</key>
  <true/>
  <key>StandardErrorPath</key>
  <string>{}</string>
</dict>
</plist>
"#,
            escaped(label),
            escaped(binary),
            escaped(errors)
        )
    }

    fn loaded(target: &str) -> bool {
        Command::new("launchctl")
            .args(["print", target])
            .output()
            .is_ok_and(|output| output.status.success())
    }

    /// `bootout` returns before launchd is done, so wait for it.
    fn bootout(target: &str) -> Result<()> {
        if !loaded(target) {
            return Ok(());
        }
        run("launchctl", &["bootout", target])?;
        for _ in 0..100 {
            if !loaded(target) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("launchd still has {target} after 10 s")
    }

    pub(super) fn install(spool: &Spool, binary: &Path) -> Result<()> {
        let (label, file, domain) = (label()?, file()?, domain());
        let errors = spool.root().join("stderr.log");
        fs::create_dir_all(file.parent().context("no LaunchAgents directory")?)?;
        fs::write(
            &file,
            plist(
                &label,
                &binary.to_string_lossy(),
                &errors.to_string_lossy(),
                instance()?.as_deref(),
            ),
        )?;
        bootout(&format!("{domain}/{label}"))?;
        // Right after a bootout, bootstrap may fail with an I/O error.
        let file = file.to_string_lossy().into_owned();
        let mut last = Ok(());
        for _ in 0..10 {
            last = check("launchctl", &["bootstrap", &domain, &file]);
            if last.is_ok() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(500));
        }
        last
    }

    pub(super) fn uninstall() -> Result<()> {
        bootout(&format!("{}/{}", domain(), label()?))?;
        let file = file()?;
        if file.exists() {
            fs::remove_file(file)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_systemd_value_keeps_its_special_characters() {
        assert_eq!(systemd::quoted(r#"/a b/50%"x"#), r#""/a b/50%%\"x""#);
        let unit = systemd::unit(Path::new("/home/me/.local/bin/omq"), Some("trial"));
        assert!(unit.contains(
            "\nEnvironment=\"OMQ_INSTANCE=trial\"\nExecStart=\"/home/me/.local/bin/omq\" run\n"
        ));
    }

    /// Ad-hoc signatures with a written rule stand in for a certificate.
    #[test]
    #[cfg(target_os = "macos")]
    fn an_upgrade_keeps_the_signature_macos_knows() {
        let dir = tempfile::tempdir().unwrap();
        let program = |name: &str, rule: Option<&str>| {
            let file = dir.path().join(name);
            fs::copy("/usr/bin/true", &file).unwrap();
            let path = file.to_string_lossy().into_owned();
            let rule = rule.map(|rule| format!("-r=designated => {rule}"));
            let mut arguments = vec!["--force", "--sign", "-", "--identifier", name];
            arguments.extend(rule.as_deref());
            arguments.push(&path);
            check("/usr/bin/codesign", &arguments).unwrap();
            file
        };
        let unsigned = program("unsigned", None);
        let signed = program("signed", Some("identifier signed or identifier next"));
        let next = program("next", None);

        assert!(signature::check(&next, &signed).is_ok());
        assert!(signature::check(&unsigned, &signed).is_err());
        assert!(signature::check(&signed, &unsigned).is_ok());
        assert!(signature::check(&unsigned, &dir.path().join("absent")).is_ok());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_plist_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.plist");
        fs::write(
            &file,
            launchd::plist("a.b", "/x & y/omq", "/tmp/<e>", Some("trial")),
        )
        .unwrap();
        check("plutil", &["-lint", &file.to_string_lossy()]).unwrap();
    }
}
