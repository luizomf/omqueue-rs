//! A whole queue in a temporary home, driven through the real binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

pub const PATIENCE: Duration = Duration::from_secs(40);

pub struct Queue {
    pub home: TempDir,
    pub binary: PathBuf,
    process: Option<Child>,
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.kill_loop();
    }
}

impl Queue {
    /// A queue whose loop isn't running yet.
    pub fn stopped() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
            binary: PathBuf::from(env!("CARGO_BIN_EXE_omq")),
            process: None,
        }
    }

    pub fn started() -> Self {
        let mut queue = Self::stopped();
        queue.start(&[]);
        queue
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    pub fn state(&self, name: &str) -> PathBuf {
        self.home.path().join("state/omq").join(name)
    }

    fn at_home(&self, mut command: Command) -> Command {
        command
            .env("HOME", self.home.path())
            .env("USER", "tester")
            .env("LOGNAME", "tester")
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("SUBMITTER_SECRET", "must not reach a job")
            .env_remove("OMQ_INSTANCE");
        command
    }

    fn command(&self) -> Command {
        self.at_home(Command::new(&self.binary))
    }

    pub fn start(&mut self, extra: &[(&str, &str)]) {
        assert!(self.process.is_none());
        // With few files allowed, as service managers start it.
        let child = self
            .at_home(Command::new("/bin/sh"))
            .args(["-c", "ulimit -Sn 256; exec \"$0\" run"])
            .arg(&self.binary)
            .envs(extra.iter().copied())
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        self.process = Some(child);
    }

    /// SIGKILL, as a crash would.
    pub fn kill_loop(&mut self) {
        if let Some(mut child) = self.process.take() {
            let _ = child.kill();
            child.wait().unwrap();
        }
    }

    /// Waits for the loop to die by itself at a crash point.
    pub fn wait_for_crash(&mut self) {
        let mut child = self.process.take().unwrap();
        eventually("the loop crashes", || child.try_wait().unwrap().is_some());
    }

    pub fn omq(&self, arguments: &[&str]) -> Output {
        self.command().args(arguments).output().unwrap()
    }

    /// Runs a command that must work and answers in JSON.
    pub fn json(&self, arguments: &[&str]) -> Value {
        let output = self.omq(arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    pub fn send(&self, action: &str, document: &Value) -> Value {
        let file = self.path("document.json");
        fs::write(&file, document.to_string()).unwrap();
        self.json(&[action, file.to_str().unwrap(), "--json"])
    }

    /// Submits a job document, with the command's directory filled in.
    pub fn submit(&self, mut document: Value) -> String {
        if document["command"]["workingDirectory"].is_null() {
            document["command"]["workingDirectory"] = json!(self.home.path());
        }
        let answer = self.send("submit", &document);
        assert_eq!(answer["state"], "queued");
        answer["jobId"].as_str().unwrap().to_owned()
    }

    pub fn sh(&self, script: &str) -> String {
        self.submit(shell(script))
    }

    pub fn show(&self, id: &str) -> Value {
        self.json(&["show", id, "--json"])
    }

    pub fn state_of(&self, id: &str) -> String {
        self.show(id)["state"].as_str().unwrap().to_owned()
    }

    /// Waits until the job has moved to `done/`, and shows it.
    pub fn finished(&self, id: &str) -> Value {
        let mut last = Value::Null;
        eventually(&format!("job {id} ends"), || {
            last = self.show(id);
            !last["finishedAt"].is_null()
                && last["output"]["stdout"]["path"]
                    .as_str()
                    .unwrap()
                    .contains("/done/")
        });
        last
    }

    pub fn wait_for_state(&self, id: &str, state: &str) {
        eventually(&format!("job {id} is {state}"), || {
            self.state_of(id) == state
        });
    }

    pub fn out(&self, id: &str) -> String {
        String::from_utf8(self.omq(&["logs", id]).stdout).unwrap()
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.state("omq.log")).unwrap_or_default()
    }

    pub fn history(&self) -> Vec<String> {
        fs::read_to_string(self.state("history.tsv"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

pub fn shell(script: &str) -> Value {
    json!({"command": {"executable": "/bin/sh", "arguments": ["-c", script]}})
}

pub fn with(mut document: Value, field: &str, value: Value) -> Value {
    document[field] = value;
    document
}

#[track_caller]
pub fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !check() {
        assert!(Instant::now() < deadline, "gave up waiting: {what}");
        thread::sleep(Duration::from_millis(25));
    }
}

pub fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}
