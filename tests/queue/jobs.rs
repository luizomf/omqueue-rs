//! What a job gets, how it ends, and what decides when it runs.

use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::common::{Queue, eventually, read, shell, with};
use serde_json::json;

#[test]
fn a_command_gets_its_arguments_input_and_a_clean_environment() {
    let queue = Queue::started();
    let id = queue.submit(json!({
        "label": "tab\there",
        "command": {
            "executable": "/bin/sh",
            "arguments": ["-c", "printf '%s\\n' \"$1\"; cat; env; echo oops >&2; ls -ld \"$TMPDIR\"", "sh", "$(date) 'x' \"y\""],
        },
        "stdin": "olá\n",
    }));
    let job = queue.finished(&id);
    assert_eq!(job["state"], "succeeded");
    assert_eq!(job["outcome"]["code"], "COMMAND_SUCCEEDED");
    assert_eq!(job["outcome"]["exitCode"], 0);
    assert_eq!(job["stdin"], "olá\n");

    let out = queue.out(&id);
    assert!(out.starts_with("$(date) 'x' \"y\"\nolá\n"), "{out}");
    let value = |name: &str| {
        out.lines()
            .find_map(|line| line.strip_prefix(&format!("{name}=")))
            .map(str::to_owned)
    };
    assert_eq!(value("OMQ_JOB_ID").as_ref(), Some(&id));
    assert_eq!(value("OMQUEUE_JOB_ID").as_ref(), Some(&id));
    assert_eq!(value("USER").as_deref(), Some("tester"));
    assert_eq!(value("HOME").as_deref(), queue.home.path().to_str());
    assert_eq!(value("SUBMITTER_SECRET"), None);
    let tmp = value("TMPDIR").unwrap();
    assert_eq!(value("TMP").as_ref(), Some(&tmp));
    assert!(tmp.starts_with("/tmp/omq-") && tmp.len() < 30, "{tmp}");
    assert!(out.contains("drwx------"), "{out}");
    eventually("its temporary directory goes", || !Path::new(&tmp).exists());

    let err = queue.omq(&["logs", &id, "--err"]);
    assert_eq!(err.stdout, b"oops\n");
    eventually("it is recorded", || queue.history().len() == 1);
    assert!(queue.history()[0].ends_with("\"tab\\there\""));
}

#[test]
fn a_job_may_open_many_files() {
    let queue = Queue::started();
    let id = queue.sh("ulimit -Sn; ulimit -Hn");
    queue.finished(&id);
    let out = queue.out(&id);
    let mut limits = out.lines().map(|line| line.parse().unwrap_or(u64::MAX));
    let (soft, hard) = (limits.next().unwrap(), limits.next().unwrap());
    assert!(soft >= hard.min(10_240), "{out}");
}

#[test]
fn an_ending_says_what_happened() {
    let queue = Queue::started();
    let exits = queue.sh("exit 3");
    let real_127 = queue.sh("exit 127");
    let killed = queue.sh("kill -KILL $$");
    let missing = queue.submit(json!({"command": {"executable": "/no/such/program"}}));
    let nowhere = queue.submit(json!({
        "command": {"executable": "/bin/sh", "workingDirectory": "/no/such/directory"}
    }));

    let job = queue.finished(&exits);
    assert_eq!(
        (&job["state"], &job["outcome"]["exitCode"]),
        (&json!("failed"), &json!(3))
    );
    assert_eq!(job["outcome"]["code"], "COMMAND_EXITED_NONZERO");
    assert_eq!(
        queue.finished(&real_127)["outcome"]["code"],
        "COMMAND_EXITED_NONZERO"
    );
    let job = queue.finished(&killed);
    assert_eq!(job["outcome"]["code"], "COMMAND_TERMINATED_BY_SIGNAL");
    assert_eq!(job["outcome"]["exitSignal"], "SIGKILL");
    for (id, name) in [
        (missing, "/no/such/program"),
        (nowhere, "/no/such/directory"),
    ] {
        let job = queue.finished(&id);
        assert_eq!(job["outcome"]["code"], "COMMAND_START_FAILED");
        assert!(
            job["outcome"]["diagnostic"]
                .as_str()
                .unwrap()
                .contains(name),
            "{job}"
        );
    }
}

#[test]
fn a_job_lasts_as_long_as_its_group() {
    let queue = Queue::started();
    let id = queue.sh("(sleep 3; echo child > late) & echo leader");
    queue.finished(&id);
    assert_eq!(read(&queue.path("late")), "child\n");
}

#[test]
fn a_process_in_another_session_doesnt_hold_its_job() {
    let queue = Queue::started();
    // `setsid` as a command is Linux only; perl has it everywhere.
    let id = queue.sh("perl -MPOSIX -e 'fork and exit; POSIX::setsid(); sleep 20' &");
    let begun = Instant::now();
    assert_eq!(queue.finished(&id)["state"], "succeeded");
    assert!(begun.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_zombie_doesnt_hold_its_job() {
    let queue = Queue::started();
    // A child ends in the job's group; its parent has left for another session
    // and never waits for it.
    let script = "perl -MPOSIX -e 'fork and exit; fork or exit; POSIX::setsid(); sleep 30'";
    let id = queue.sh(script);
    let begun = Instant::now();
    assert_eq!(queue.finished(&id)["state"], "succeeded");
    assert!(begun.elapsed() < Duration::from_secs(20));
}

#[test]
fn a_limit_that_passes_after_the_command_ended_changes_nothing() {
    let queue = Queue::started();
    // As above, so only a zombie is there to signal when the time is up: before
    // the 5 s after which the supervisor looks at the members anyway.
    let script =
        "perl -MPOSIX -e 'fork and exit 3; fork or exit; POSIX::setsid(); sleep 30'; exit $?";
    let ended = queue.submit(with(shell(script), "timeoutMs", json!(2000)));
    // A living one is another matter: the job isn't over.
    let alive = queue.submit(with(shell("sleep 60 & exit 3"), "timeoutMs", json!(2000)));
    let outcome = |id| queue.finished(id)["outcome"].clone();
    assert_eq!(outcome(&alive)["code"], "EXECUTION_TIMED_OUT");
    let ended = outcome(&ended);
    assert_eq!(ended["code"], "COMMAND_EXITED_NONZERO");
    assert_eq!(ended["exitCode"], 3);
}

#[test]
fn a_timeout_ends_the_whole_group() {
    let queue = Queue::started();
    let script = "trap '' TERM; (trap 'echo child >> ended; exit' TERM; while :; do sleep 0.1; done) & while :; do sleep 0.1; done";
    let id = queue.submit(with(shell(script), "timeoutMs", json!(1500)));
    let job = queue.finished(&id);
    assert_eq!(job["state"], "failed");
    assert_eq!(job["outcome"]["code"], "EXECUTION_TIMED_OUT");
    assert_eq!(read(&queue.path("ended")), "child\n");
}

#[test]
fn a_waiting_job_and_a_running_one_can_be_cancelled() {
    let queue = Queue::started();
    let key = |script| with(shell(script), "concurrencyKey", json!("k"));
    let running = queue.submit(key("sleep 60"));
    let waiting = queue.submit(key("touch never"));
    queue.wait_for_state(&running, "running");
    for id in [&waiting, &running] {
        assert!(queue.omq(&["cancel", id]).status.success());
        let job = queue.finished(id);
        assert_eq!(job["state"], "cancelled");
        assert_eq!(job["outcome"]["code"], "CANCELLATION_CONFIRMED");
        assert_eq!(queue.omq(&["cancel", id]).status.code(), Some(1));
    }
    assert!(!queue.path("never").exists());
}

#[test]
fn too_much_output_stops_the_job() {
    let queue = Queue::started();
    let id = queue.sh("head -c 70000000 /dev/zero; sleep 60");
    let job = queue.finished(&id);
    assert_eq!(job["outcome"]["code"], "OUTPUT_LIMIT_EXCEEDED");
}

#[test]
fn a_key_serializes_and_doesnt_block_others() {
    let queue = Queue::stopped();
    let step = |name: &str| {
        let script = format!("echo +{name} >> order; sleep 1; echo -{name} >> order");
        with(shell(&script), "concurrencyKey", json!("k"))
    };
    let ids: Vec<String> = ["a", "b", "c"]
        .iter()
        .map(|name| queue.submit(step(name)))
        .collect();
    let free = queue.sh("cp order seen");
    let mut queue = queue;
    queue.start(&[]);
    queue.finished(&free);
    for id in &ids {
        assert_eq!(queue.finished(id)["state"], "succeeded");
    }
    assert_eq!(read(&queue.path("order")), "+a\n-a\n+b\n-b\n+c\n-c\n");
    assert!(!read(&queue.path("seen")).contains("+b"));
}

#[test]
fn capacity_bounds_what_runs_together() {
    let mut queue = Queue::stopped();
    let script = "echo x >> live; wc -l < live >> seen; sleep 1; sed -i.bak 1d live";
    let ids: Vec<String> = (0..5).map(|_| queue.sh(script)).collect();
    queue.start(&[]);
    let mut most = 0;
    eventually("all end", || {
        let running = fs::read_dir(queue.state("run")).unwrap().count();
        most = most.max(running);
        queue.history().len() == ids.len()
    });
    assert_eq!(most, 2);
}

#[test]
fn logs_follow_a_job_from_waiting_to_its_end() {
    let queue = Queue::started();
    let id = queue.sh("sleep 2; for n in 1 2 3; do echo line $n; echo err $n >&2; sleep 0.5; done");
    let output = queue.omq(&["logs", &id, "-f"]);
    assert_eq!(output.stdout, b"line 1\nline 2\nline 3\n");
    assert_eq!(output.stderr, b"err 1\nerr 2\nerr 3\n");
}

#[test]
fn one_shots_and_crons_run_through_the_loop() {
    let queue = Queue::started();
    let mut document = shell("echo ran >> fired");
    document["command"]["workingDirectory"] = json!(queue.home.path());
    document["label"] = json!("due");
    let past = with(document.clone(), "at", json!("2026-01-01T12:00:00Z"));
    let answer = queue.send("schedule-add", &past);
    let id = answer["scheduleId"].as_str().unwrap();
    eventually("it fires", || read(&queue.path("fired")) == "ran\n");

    let all = queue.json(&["schedules", "--all", "--label", "due", "--json"]);
    assert_eq!(all["schedules"][0]["status"], "completed");
    let active = queue.json(&["schedules", "--json"]);
    assert_eq!(active["schedules"], json!([]));
    let jobs = queue.json(&["ls", "--label", "due", "--json"]);
    assert_eq!(jobs["jobs"][0]["origin"]["scheduleId"], id);
    assert_eq!(queue.json(&["export", id])["at"], "2026-01-01T12:00:00Z");

    let mut cron = with(document, "cron", json!("* * * * *"));
    cron["timeZone"] = json!("America/Sao_Paulo");
    cron["scheduleId"] = json!("mine");
    queue.send("schedule-add", &cron);
    eventually("the current minute fires", || {
        read(&queue.path("fired")).lines().count() == 2
    });
    let file = queue.path("document.json");
    let again = queue.omq(&["schedule-add", file.to_str().unwrap()]);
    assert_eq!(again.status.code(), Some(2));
    assert!(queue.omq(&["unschedule", "mine"]).status.success());
    eventually("it goes", || !queue.state("schedules/mine.json").exists());
    assert!(queue.omq(&["unschedule", "mine"]).status.success());
}

#[test]
fn a_removed_schedule_says_so_before_the_loop_sees_it() {
    let queue = Queue::stopped();
    let mut document = with(shell("true"), "at", json!("2030-01-01T12:00:00Z"));
    document["command"]["workingDirectory"] = json!("/");
    document["scheduleId"] = json!("mine");
    queue.send("schedule-add", &document);
    assert!(queue.omq(&["unschedule", "mine"]).status.success());
    let active = queue.json(&["schedules", "--json"]);
    assert_eq!(active["schedules"], json!([]));
    let all = queue.json(&["schedules", "--all", "--json"]);
    assert_eq!(all["schedules"][0]["status"], "removed");
    assert_eq!(
        queue.json(&["export", "mine"])["at"],
        "2030-01-01T12:00:00Z"
    );
}

#[test]
fn a_damaged_schedule_doesnt_hide_the_others() {
    let queue = Queue::started();
    let mut document = shell("echo ran >> fired");
    document["command"]["workingDirectory"] = json!(queue.home.path());
    for id in ["cut", "good"] {
        let mut later = with(document.clone(), "at", json!("2100-01-01T12:00:00Z"));
        later["scheduleId"] = json!(id);
        queue.send("schedule-add", &later);
    }
    let file = queue.state("schedules/cut.json");
    fs::write(&file, "{").unwrap();

    let listed = |arguments: &[&str], damaged: &Path| {
        let output = queue.omq(arguments);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let errors = String::from_utf8(output.stderr).unwrap();
        assert!(errors.contains(damaged.to_str().unwrap()), "{errors}");
        String::from_utf8(output.stdout).unwrap()
    };
    let ids = |text: &str| -> Vec<String> {
        let value: serde_json::Value = serde_json::from_str(text).unwrap();
        let rows = value["schedules"].as_array().unwrap();
        let id = |row: &serde_json::Value| row["scheduleId"].as_str().unwrap().to_owned();
        rows.iter().map(id).collect()
    };
    assert!(listed(&["schedules"], &file).starts_with("good "));
    assert_eq!(ids(&listed(&["schedules", "--json"], &file)), ["good"]);

    // The loop goes on too.
    let mut due = with(document, "at", json!("2026-01-01T12:00:00Z"));
    due["scheduleId"] = json!("due");
    queue.send("schedule-add", &due);
    eventually("it fires", || read(&queue.path("fired")) == "ran\n");
    let ended = queue.state("schedules/done/due.json");
    eventually("it ends", || ended.exists());

    // Removed, it's out of the way of what is active, and still told with --all.
    assert!(queue.omq(&["unschedule", "cut"]).status.success());
    let removed = queue.state("schedules/done/cut.json");
    eventually("it goes", || removed.exists() && !file.exists());
    assert_eq!(
        ids(&queue.json(&["schedules", "--json"]).to_string()),
        ["good"]
    );
    let all = listed(&["schedules", "--all", "--json"], &removed);
    assert_eq!(ids(&all), ["good", "due"]);
}

#[test]
fn a_large_input_arrives_whole() {
    let queue = Queue::started();
    let input = "\"\\\n".repeat(400_000);
    let id = queue.submit(with(shell("wc -c"), "stdin", json!(input)));
    queue.finished(&id);
    assert_eq!(queue.out(&id).trim(), "1200000");
}

#[test]
fn mistakes_have_their_own_exit_codes() {
    let queue = Queue::stopped();
    let code = |arguments: &[&str]| queue.omq(arguments).status.code();
    let nobody = "01890a5d-ac96-774b-bcce-b302099a8057";
    for arguments in [
        ["show", nobody],
        ["cancel", nobody],
        ["logs", nobody],
        ["export", nobody],
        ["unschedule", nobody],
    ] {
        assert_eq!(code(&arguments), Some(3), "{arguments:?}");
    }
    assert_eq!(code(&["show", "../run"]), Some(2));
    assert_eq!(code(&["submit", "/no/such/file"]), Some(1));
    assert_eq!(code(&["typo"]), Some(2));
    fs::write(queue.path("big.json"), " ".repeat(4 * 1024 * 1024 + 1)).unwrap();
    assert_eq!(
        code(&["submit", queue.path("big.json").to_str().unwrap()]),
        Some(2)
    );
}

#[test]
fn status_tells_a_working_queue_from_a_stopped_one() {
    let mut queue = Queue::stopped();
    let status = queue.omq(&["status", "--json"]);
    assert_eq!(status.status.code(), Some(1));
    let value: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(value["loopRunning"], false);

    queue.start(&[]);
    eventually("healthy", || queue.omq(&["status"]).status.success());
    // A second loop must not start, and asking for status must not disturb.
    let second = queue.omq(&["run"]);
    assert_eq!(second.status.code(), Some(1));
    assert!(queue.omq(&["status"]).status.success());

    // The loop goes on, but it can't read this job: a directory isn't a file.
    let stuck = queue.state("queue").join("stuck");
    fs::create_dir_all(stuck.join("job.json")).unwrap();
    eventually("it says so", || {
        let status = queue.omq(&["status"]);
        !status.status.success() && String::from_utf8_lossy(&status.stdout).contains("stuck")
    });
    fs::remove_dir_all(stuck).unwrap();
    eventually("healthy again", || queue.omq(&["status"]).status.success());

    fs::write(queue.state("schedules/broken.json"), "{").unwrap();
    let value = queue.omq(&["status", "--json"]);
    assert_eq!(value.status.code(), Some(1));
    assert!(String::from_utf8(value.stdout).unwrap().contains("broken"));
    thread::sleep(Duration::from_millis(100));
}

#[test]
fn an_instance_is_a_separate_queue() {
    let queue = Queue::stopped();
    queue.sh("true");
    let output = std::process::Command::new(&queue.binary)
        .args(["ls", "--json"])
        .env("HOME", queue.home.path())
        .env("XDG_STATE_HOME", queue.path("state"))
        .env("OMQ_INSTANCE", "trial")
        .output()
        .unwrap();
    assert_eq!(output.stdout, b"{\"jobs\":[]}\n");
    assert!(queue.path("state/omq-trial").is_dir());
}

#[test]
fn two_queues_can_run_the_same_occurrence() {
    let queues = [Queue::started(), Queue::started()];
    for queue in &queues {
        let script = "echo $TMPDIR > tmpdir; sleep 2; test -d $TMPDIR && echo kept > kept";
        let mut schedule = shell(script);
        schedule["command"]["workingDirectory"] = json!(queue.home.path());
        schedule["scheduleId"] = json!("same");
        schedule["at"] = json!("2026-01-01T12:00:00Z");
        queue.send("schedule-add", &schedule);
    }
    for queue in &queues {
        eventually("its job ends", || queue.history().len() == 1);
        assert_eq!(read(&queue.path("kept")), "kept\n");
    }
    assert_ne!(
        read(&queues[0].path("tmpdir")),
        read(&queues[1].path("tmpdir"))
    );
}

#[test]
fn a_command_gets_three_descriptors_and_default_signals() {
    let queue = Queue::started();
    // `yes` ends by SIGPIPE only if that isn't ignored.
    let id = queue
        .sh("for n in 0 1 2 3 4 5 6 7 8 9; do test -e /dev/fd/$n && echo $n; done; yes | head -1");
    assert_eq!(queue.finished(&id)["state"], "succeeded");
    assert_eq!(queue.out(&id), "0\n1\n2\ny\n");
    assert_eq!(queue.omq(&["logs", &id, "--err"]).stdout, b"");
}

#[test]
fn a_command_line_makes_the_same_job_a_document_does() {
    let queue = Queue::started();
    let dir = queue.home.path().to_str().unwrap();
    let submitted = queue.json(&[
        "submit",
        "--label",
        "greeting",
        "--key",
        "k",
        "--timeout",
        "2m",
        "--dir",
        dir,
        "--json",
        "--",
        "sh",
        "-c",
        "echo \"$1\"; pwd -P",
        "sh",
        "--label=x y",
    ]);
    let id = submitted["jobId"].as_str().unwrap();
    let job = queue.finished(id);
    assert_eq!(job["state"], "succeeded");
    assert_eq!(job["label"], "greeting");
    assert_eq!(job["concurrencyKey"], "k");
    assert_eq!(job["timeoutMs"], 120_000);
    let here = queue.home.path().canonicalize().unwrap();
    assert_eq!(queue.out(id), format!("--label=x y\n{}\n", here.display()));

    let unnamed = queue.json(&["submit", "--json", "--", "echo", "good\tday"]);
    queue.finished(unnamed["jobId"].as_str().unwrap());
    let listed = String::from_utf8(queue.omq(&["ls"]).stdout).unwrap();
    assert!(
        listed.contains("  echo good day  COMMAND_SUCCEEDED\n"),
        "{listed}"
    );
    assert!(listed.contains("  \"greeting\"  "), "{listed}");
    // The word people type first.
    assert_eq!(queue.omq(&["list"]).stdout, listed.as_bytes());
}

#[test]
fn a_command_line_makes_a_schedule() {
    let queue = Queue::stopped();
    let add = |arguments: &[&str]| {
        let arguments = [
            &["schedule-add", "--json"],
            arguments,
            &["--", "echo", "hi"],
        ]
        .concat();
        queue.json(&arguments)["scheduleId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let cron = add(&["--cron", "0 9 * * 1-5", "--tz", "Europe/Lisbon"]);
    let once = add(&["--at", "2100-01-31T10:00:00Z", "--label", "party"]);
    let far = add(&["--at", "2100-01-31 18:00", "--tz", "Asia/Tokyo"]);
    let document = |id: &str| -> serde_json::Value {
        serde_json::from_slice(&queue.omq(&["export", id]).stdout).unwrap()
    };
    assert_eq!(document(&cron)["cron"], "0 9 * * 1-5");
    assert_eq!(document(&cron)["timeZone"], "Europe/Lisbon");
    assert_eq!(document(&once)["at"], "2100-01-31T10:00:00Z");
    assert_eq!(document(&far)["at"], "2100-01-31T09:00:00Z");
    let listed = String::from_utf8(queue.omq(&["schedules"]).stdout).unwrap();
    assert!(
        listed.contains("  enabled    echo hi  0 9 * * 1-5 (Europe/Lisbon)\n"),
        "{listed}"
    );
    assert!(
        listed.contains("  enabled    \"party\"  2100-01-31 "),
        "{listed}"
    );
}

#[test]
fn a_wrong_command_line_queues_nothing() {
    let queue = Queue::stopped();
    for (arguments, says) in [
        (&["submit"][..], "required"),
        (&["submit", "job.json", "--", "true"], "cannot be used with"),
        (
            &["submit", "--label", "x", "job.json"],
            "cannot be used with",
        ),
        (
            &["submit", "--timeout", "soon", "--", "true"],
            "expected a number",
        ),
        (&["submit", "--", "no-such-program"], "sh -c"),
        (
            &["submit", "--dir", "/no/such", "--", "true"],
            "no such directory",
        ),
        (&["schedule-add", "--", "true"], "--cron"),
        (
            &["schedule-add", "--cron", "0 9 * *", "--", "true"],
            "cron:",
        ),
        (
            &[
                "schedule-add",
                "--cron",
                "0 9 * * *",
                "--tz",
                "Mars",
                "--",
                "true",
            ],
            "unknown time zone",
        ),
        (
            &["schedule-add", "--at", "2001-01-01 10:00", "--", "true"],
            "in the past",
        ),
        (
            &[
                "schedule-add",
                "--at",
                "2100-01-01 10:00",
                "--cron",
                "0 9 * * *",
                "--",
                "true",
            ],
            "cannot be used with",
        ),
    ] {
        let output = queue.omq(arguments);
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{arguments:?}: {error}");
        assert!(error.contains(says), "{arguments:?}: {error}");
    }
    assert_eq!(queue.json(&["ls", "--json"])["jobs"], json!([]));
    assert_eq!(queue.json(&["schedules", "--json"])["schedules"], json!([]));
    // One that is fine says when nobody is there to run it.
    let output = queue.omq(&["submit", "--", "true"]);
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("omq install"));
}
