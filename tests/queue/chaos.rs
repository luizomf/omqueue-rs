//! The loop dies again and again, at no particular step.

use std::collections::HashMap;
use std::fs;
use std::thread;
use std::time::Duration;

use serde_json::json;

use crate::common::{Queue, eventually, read, shell, with};

#[test]
fn a_loop_that_keeps_dying_runs_every_job_once() {
    let mut queue = Queue::stopped();
    fs::create_dir_all(queue.path("config/omq")).unwrap();
    fs::write(queue.path("config/omq/config.json"), r#"{"capacity": 6}"#).unwrap();
    let ids: Vec<String> = (0..60)
        .map(|n| {
            let script = format!(
                "echo + {n} >> key{0}; sleep 0.{1}; echo - {n} >> key{0}; echo {n} >> runs",
                n % 3,
                n % 4
            );
            let key = json!(format!("k{}", n % 3));
            queue.submit(with(shell(&script), "concurrencyKey", key))
        })
        .collect();

    let mut lives = 0_u64;
    while queue.history().len() < ids.len() - 6 {
        lives += 1;
        assert!(lives < 400, "{}", queue.log());
        queue.start(&[]);
        // From too short to claim anything to a whole tick.
        thread::sleep(Duration::from_millis(5 + lives * 137 % 200));
        queue.kill_loop();
    }
    queue.start(&[]);
    eventually("every job ends", || queue.history().len() >= ids.len());

    for id in &ids {
        assert_eq!(queue.finished(id)["state"], "succeeded");
    }
    let mut runs: HashMap<String, u32> = HashMap::new();
    for line in read(&queue.path("runs")).lines() {
        *runs.entry(line.to_owned()).or_default() += 1;
    }
    assert_eq!(runs.len(), ids.len());
    assert!(runs.values().all(|&times| times == 1), "{runs:?}");
    // One key's jobs never overlap: each start is followed by its own end.
    for key in 0..3 {
        let order = read(&queue.path(&format!("key{key}")));
        let steps: Vec<&str> = order.lines().collect();
        for pair in steps.chunks(2) {
            assert_eq!(pair[0].replace('+', "-"), pair[1], "key{key}: {order}");
        }
    }
    // Each job is in the history once, and nothing was set aside.
    let mut logged: Vec<String> = queue
        .history()
        .iter()
        .map(|line| line.split('\t').nth(1).unwrap().to_owned())
        .collect();
    logged.sort();
    logged.dedup();
    assert_eq!(logged.len(), ids.len());
    assert_eq!(fs::read_dir(queue.state("bad")).unwrap().count(), 0);
    eprintln!("{lives} lives");
}

#[test]
fn a_job_cancelled_before_it_started_never_ran() {
    let queue = Queue::started();
    let mut ids = Vec::new();
    for n in 0..40 {
        ids.push(queue.sh("echo $OMQ_JOB_ID >> runs; sleep 0.2"));
        // Anywhere in the loop's second.
        thread::sleep(Duration::from_millis(n * 53 % 1100));
        queue.omq(&["cancel", &ids[ids.len() - 1]]);
    }
    let mut early = 0;
    for id in &ids {
        let job = queue.finished(id);
        if job["outcome"]["diagnostic"] == "Cancelled before it started." {
            early += 1;
            assert!(!read(&queue.path("runs")).contains(id.as_str()), "{job}");
        }
    }
    assert!((1..40).contains(&early), "{early} of 40");
    eventually("nothing is left behind", || {
        ["run", "queue", "bad"]
            .iter()
            .all(|place| fs::read_dir(queue.state(place)).unwrap().count() == 0)
    });
}
