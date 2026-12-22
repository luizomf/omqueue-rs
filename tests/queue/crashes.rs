//! Kill the loop or a supervisor at every step: no job is lost, none runs
//! twice, none stays stuck.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::common::{Queue, eventually, read, shell, with};
use serde_json::{Value, json};

fn crash_at<'a>(step: &'a str, marker: &'a Path) -> [(&'a str, &'a str); 2] {
    [
        ("OMQ_TEST_CRASH", step),
        ("OMQ_TEST_CRASH_ONCE", marker.to_str().unwrap()),
    ]
}

fn pid_file(queue: &Queue, id: &str) -> Option<Value> {
    let text = fs::read_to_string(queue.state("run").join(id).join("pid")).ok()?;
    Some(serde_json::from_str(&text).unwrap())
}

fn kill(pid: &str) {
    assert!(
        // The shell's own: not every system has a /bin/kill.
        Command::new("/bin/sh")
            .args(["-c", "kill -KILL \"$1\"", "sh", pid])
            .status()
            .unwrap()
            .success()
    );
}

/// The supervisor is the parent of the job's first process.
fn kill_supervisor(queue: &Queue, id: &str) {
    let pid = pid_file(queue, id).unwrap()["pid"].to_string();
    let parent = if cfg!(target_os = "linux") {
        // After the name, which ends at the last parenthesis: state, parent.
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let (_, fields) = stat.rsplit_once(')').unwrap();
        fields.split_whitespace().nth(1).unwrap().to_owned()
    } else {
        let ps = Command::new("ps")
            .args(["-o", "ppid=", "-p", &pid])
            .output()
            .unwrap();
        String::from_utf8(ps.stdout).unwrap().trim().to_owned()
    };
    kill(&parent);
}

#[test]
fn a_loop_killed_at_any_step_loses_and_repeats_nothing() {
    for step in [
        "claim-after-rename",
        "claim-after-lock",
        "claim-after-spawn",
        "finish-before-history",
    ] {
        let mut queue = Queue::stopped();
        let id = queue.sh("echo ran >> runs");
        let marker = queue.path("crashed");
        queue.start(&crash_at(step, &marker));
        queue.wait_for_crash();
        queue.start(&[]);
        assert_eq!(queue.finished(&id)["state"], "succeeded", "{step}");
        assert_eq!(read(&queue.path("runs")), "ran\n", "{step}");
        eventually("it is recorded", || queue.history().len() == 1);
    }
}

#[test]
fn a_loop_killed_while_firing_makes_one_job() {
    let mut queue = Queue::stopped();
    let mut document = shell("echo ran >> runs");
    document["command"]["workingDirectory"] = json!(queue.home.path());
    document["at"] = json!("2026-01-01T12:00:00Z");
    queue.send("schedule-add", &document);
    let marker = queue.path("crashed");
    queue.start(&crash_at("schedule-before-state", &marker));
    queue.wait_for_crash();
    queue.start(&[]);
    eventually("it runs", || queue.history().len() == 1);
    eventually("the schedule is closed", || {
        queue.json(&["schedules", "--json"])["schedules"] == json!([])
    });
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(read(&queue.path("runs")), "ran\n");
}

#[test]
fn a_supervisor_that_died_before_its_command_started() {
    // Before the pid is recorded nothing can have run: the job goes again.
    let mut queue = Queue::stopped();
    let id = queue.sh("echo ran >> runs");
    let marker = queue.path("crashed");
    queue.start(&crash_at("supervisor-before-pid", &marker));
    assert_eq!(queue.finished(&id)["state"], "succeeded");
    assert!(marker.exists());
    assert_eq!(read(&queue.path("runs")), "ran\n");

    // Once recorded it may have: it ends unknown, and here it never ran.
    let mut queue = Queue::stopped();
    let id = queue.sh("echo ran >> runs");
    let marker = queue.path("crashed");
    queue.start(&crash_at("supervisor-before-go", &marker));
    let job = queue.finished(&id);
    assert_eq!(job["state"], "unknown");
    assert_eq!(job["outcome"]["reason"], "supervisor_lost");
    assert!(!queue.path("runs").exists());
}

#[test]
fn a_supervisor_that_died_later_leaves_an_unknown_job_that_ran_once() {
    for step in ["supervisor-after-go", "supervisor-before-status"] {
        let mut queue = Queue::stopped();
        let id = queue.sh("echo ran >> runs");
        let marker = queue.path("crashed");
        queue.start(&crash_at(step, &marker));
        let job = queue.finished(&id);
        assert_eq!(job["state"], "unknown", "{step}");
        assert_eq!(job["outcome"]["code"], "EXECUTION_OUTCOME_UNKNOWN");
        assert_eq!(read(&queue.path("runs")), "ran\n", "{step}");
    }
}

#[test]
fn an_orphaned_command_keeps_its_key_until_it_ends() {
    let queue = Queue::started();
    let key = |script| with(shell(script), "concurrencyKey", json!("k"));
    let first = queue.submit(key("touch started; sleep 7; echo first >> order"));
    let second = queue.submit(key("echo second >> order"));
    // Its pid is recorded a little before it may run.
    eventually("it runs", || queue.path("started").exists());
    kill_supervisor(&queue, &first);
    assert_eq!(
        queue.finished(&first)["outcome"]["reason"],
        "supervisor_lost"
    );
    queue.finished(&second);
    assert_eq!(read(&queue.path("order")), "first\nsecond\n");
}

#[test]
fn an_orphaned_command_can_be_cancelled() {
    let queue = Queue::started();
    let id = queue.sh("touch started; sleep 60");
    eventually("it runs", || queue.path("started").exists());
    kill_supervisor(&queue, &id);
    assert!(queue.omq(&["cancel", &id]).status.success());
    let begun = Instant::now();
    assert_eq!(queue.finished(&id)["state"], "unknown");
    assert!(begun.elapsed() < Duration::from_secs(30));
    assert!(queue.log().contains(&id));
}

#[test]
fn a_loop_that_dies_doesnt_touch_a_running_job() {
    let mut queue = Queue::started();
    let id = queue.sh("sleep 4; echo done > result");
    eventually("it starts", || pid_file(&queue, &id).is_some());
    queue.kill_loop();
    // It takes the lock at once, though the job still runs.
    queue.start(&[]);
    eventually("healthy", || queue.omq(&["status"]).status.success());
    assert_eq!(queue.state_of(&id), "running");
    assert_eq!(queue.finished(&id)["state"], "succeeded");
    assert_eq!(read(&queue.path("result")), "done\n");
}

#[test]
fn a_job_can_end_while_no_loop_runs() {
    let mut queue = Queue::started();
    let id = queue.sh("sleep 2; exit 4");
    eventually("it starts", || pid_file(&queue, &id).is_some());
    queue.kill_loop();
    eventually("its supervisor records it", || {
        queue.state_of(&id) == "failed"
    });
    queue.start(&[]);
    assert_eq!(queue.finished(&id)["outcome"]["exitCode"], 4);
}

#[test]
fn a_reboot_ends_what_ran_and_keeps_what_waited() {
    let mut queue = Queue::stopped();
    let key = |script| with(shell(script), "concurrencyKey", json!("k"));
    let running = queue.submit(key("touch started; sleep 300"));
    let waiting = queue.submit(key("echo ran >> runs"));
    queue.start(&[("OMQ_TEST_BOOT_ID", "before")]);
    // Not only its pid: until the command runs, it ends with its supervisor.
    eventually("it starts", || queue.path("started").exists());
    queue.kill_loop();
    let pid = pid_file(&queue, &running).unwrap()["pid"].to_string();
    kill_supervisor(&queue, &running);
    kill(&format!("-{pid}"));

    queue.start(&[("OMQ_TEST_BOOT_ID", "after")]);
    let job = queue.finished(&running);
    assert_eq!(job["state"], "unknown");
    assert_eq!(job["outcome"]["reason"], "host_reboot");
    assert_eq!(queue.finished(&waiting)["state"], "succeeded");
    assert_eq!(read(&queue.path("runs")), "ran\n");
}

#[test]
fn an_upgrade_leaves_running_jobs_alone() {
    let mut queue = Queue::stopped();
    let installed = queue.path("omq");
    fs::copy(&queue.binary, &installed).unwrap();
    queue.binary.clone_from(&installed);
    queue.start(&[]);
    let id = queue.sh("sleep 4; echo done > result");
    eventually("it starts", || pid_file(&queue, &id).is_some());

    let new = queue.path("omq.new");
    fs::copy(env!("CARGO_BIN_EXE_omq"), &new).unwrap();
    fs::rename(&new, &installed).unwrap();
    // The old loop still works, then the new one takes over.
    let between = queue.sh("true");
    assert_eq!(queue.finished(&between)["state"], "succeeded");
    queue.kill_loop();
    queue.start(&[]);
    assert_eq!(queue.finished(&id)["state"], "succeeded");
    assert_eq!(read(&queue.path("result")), "done\n");
}
