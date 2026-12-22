//! Schedules under a clock the test controls. Capacity 0 keeps every job in
//! the queue: running them is `tests/queue/`.

use super::*;

struct Rig {
    _dir: tempfile::TempDir,
    spool: Spool,
    engine: Engine,
}

fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

fn minutes(count: i64) -> SignedDuration {
    SignedDuration::from_mins(count)
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::at(dir.path().join("omq")).unwrap();
        let engine = Engine::new(spool.clone(), 0).unwrap();
        Self {
            _dir: dir,
            spool,
            engine,
        }
    }

    /// A new process: whatever was only in memory is gone.
    fn restart(&mut self) {
        self.engine = Engine::new(self.spool.clone(), 0).unwrap();
    }

    fn add(&self, id: &str, when: &str) {
        let document = format!(
            r#"{{"scheduleId":"{id}","command":{{"executable":"/bin/true","workingDirectory":"/"}},{when}}}"#
        );
        let schedule = Schedule::from_document(document.as_bytes()).unwrap();
        self.spool.add_schedule(&schedule).unwrap();
    }

    fn every_five(&self, id: &str, frontier: &str) {
        self.add(
            id,
            &format!(r#""cron":"*/5 * * * *","timeZone":"UTC","frontier":"{frontier}""#),
        );
    }

    fn tick(&mut self, now: &str) {
        self.engine.tick(at(now)).unwrap();
    }

    /// The instants of the jobs waiting, in order.
    fn queued(&self) -> Vec<String> {
        files::names(&self.spool.queue())
            .unwrap()
            .iter()
            .map(|id| {
                let job = read_job(&self.spool.queue().join(id), id).unwrap();
                match job.origin {
                    Origin::Schedule { scheduled_at, .. } => scheduled_at.to_string(),
                    Origin::Manual => "manual".to_owned(),
                }
            })
            .collect()
    }

    /// Ends every waiting job, as if it had run.
    fn finish_all(&mut self) {
        for id in files::names(&self.spool.queue()).unwrap() {
            let dir = self.spool.queue().join(&id);
            let status = Outcome::new("COMMAND_SUCCEEDED", "").into_status(None, now());
            files::replace_json(&self.spool.tmp(), &dir.join("status.json"), &status).unwrap();
            self.engine.finish(&id, &dir, &status).unwrap();
        }
    }

    fn state(&self, id: &str) -> ScheduleState {
        files::read_json(&self.spool.schedule_state(id))
            .unwrap()
            .unwrap()
    }

    fn heartbeat(&self, last: &str) {
        let file = files::truncate(&self.spool.heartbeat()).unwrap();
        file.set_modified(system_time(at(last))).unwrap();
    }
}

#[test]
fn a_new_schedule_fires_from_its_own_minute_on() {
    let mut rig = Rig::new();
    rig.every_five("s", "2027-01-01T11:59:00Z");
    rig.tick("2027-01-01T12:00:20Z");
    assert_eq!(rig.queued(), ["2027-01-01T12:00:00Z"]);
    rig.finish_all();
    rig.tick("2027-01-01T12:04:59Z");
    assert_eq!(rig.queued(), [] as [std::string::String; 0]);
    rig.tick("2027-01-01T12:05:00Z");
    assert_eq!(rig.queued(), ["2027-01-01T12:05:00Z"]);
}

#[test]
fn missed_minutes_become_one_late_job_for_the_newest() {
    let mut rig = Rig::new();
    rig.every_five("s", "2027-01-01T12:00:00Z");
    rig.tick("2027-01-01T13:07:30Z");
    assert_eq!(rig.queued(), ["2027-01-01T13:05:00Z"]);
    let id = &files::names(&rig.spool.queue()).unwrap()[0];
    let job = read_job(&rig.spool.queue().join(id), id).unwrap();
    let Origin::Schedule {
        lateness_ms,
        local_minute,
        ..
    } = job.origin
    else {
        panic!("not from a schedule");
    };
    assert_eq!(lateness_ms, 150_000);
    assert_eq!(local_minute.as_deref(), Some("2027-01-01T13:05"));
}

#[test]
fn a_minute_is_skipped_while_the_last_job_waits() {
    let mut rig = Rig::new();
    rig.every_five("s", "2027-01-01T12:00:00Z");
    rig.tick("2027-01-01T12:05:00Z");
    rig.tick("2027-01-01T12:10:00Z");
    assert_eq!(rig.queued(), ["2027-01-01T12:05:00Z"]);
    assert_eq!(
        rig.state("s").last_skipped_at,
        Some(at("2027-01-01T12:10:00Z"))
    );
    rig.finish_all();
    // The skipped minute doesn't come back.
    rig.tick("2027-01-01T12:11:00Z");
    assert_eq!(rig.queued(), [] as [std::string::String; 0]);
}

#[test]
fn an_occurrence_never_gets_a_second_job() {
    let mut rig = Rig::new();
    rig.every_five("s", "2027-01-01T12:00:00Z");
    rig.tick("2027-01-01T12:05:00Z");

    // A crash before the state was written, with the job waiting, then ended.
    for ended in [false, true] {
        if ended {
            rig.finish_all();
        }
        fs::remove_file(rig.spool.schedule_state("s")).unwrap();
        rig.restart();
        rig.tick("2027-01-01T12:05:30Z");
        assert_eq!(rig.queued().len(), usize::from(!ended));
        assert_eq!(rig.state("s").frontier, Some(at("2027-01-01T12:05:00Z")));
    }
}

#[test]
fn a_clock_going_back_repeats_nothing_and_freezes_nothing() {
    let mut rig = Rig::new();
    rig.every_five("s", "2027-01-01T12:00:00Z");
    rig.tick("2027-01-01T12:05:00Z");
    rig.finish_all();

    // A small correction across the minute.
    rig.tick("2027-01-01T12:04:59Z");
    rig.tick("2027-01-01T12:05:01Z");
    assert_eq!(rig.queued(), [] as [std::string::String; 0]);

    // Three hours back: minutes there fire, and 12:05 still doesn't repeat.
    rig.tick("2027-01-01T09:05:00Z");
    assert_eq!(rig.queued(), ["2027-01-01T09:05:00Z"]);
    rig.finish_all();
    rig.restart();
    rig.tick("2027-01-01T12:05:10Z");
    assert_eq!(rig.queued(), [] as [std::string::String; 0]);
    rig.tick("2027-01-01T12:10:00Z");
    assert_eq!(rig.queued(), ["2027-01-01T12:10:00Z"]);
}

#[test]
fn a_one_shot_fires_once_even_late() {
    let mut rig = Rig::new();
    rig.add("once", r#""at":"2027-01-01T12:00:00Z""#);
    rig.tick("2027-01-01T11:59:59Z");
    assert_eq!(rig.queued(), [] as [std::string::String; 0]);
    rig.restart();
    rig.tick("2027-01-02T08:00:00Z");
    assert_eq!(rig.queued(), ["2027-01-01T12:00:00Z"]);
    assert!(!rig.spool.schedule_file("once").exists());

    rig.finish_all();
    rig.restart();
    rig.tick("2027-01-02T08:01:00Z");
    assert_eq!(rig.queued(), [] as [std::string::String; 0]);
}

#[test]
fn a_crash_before_a_one_shot_is_closed_doesnt_repeat_it() {
    let mut rig = Rig::new();
    rig.add("once", r#""at":"2027-01-01T12:00:00Z""#);
    let copy = fs::read(rig.spool.schedule_file("once")).unwrap();
    rig.tick("2027-01-01T12:00:00Z");
    rig.finish_all();
    fs::write(rig.spool.schedule_file("once"), copy).unwrap();
    rig.restart();
    rig.tick("2027-01-01T12:00:05Z");
    assert_eq!(rig.queued(), [] as [std::string::String; 0]);
    assert!(!rig.spool.schedule_file("once").exists());
}

#[test]
fn a_hundred_one_shots_due_together_all_fire() {
    let mut rig = Rig::new();
    for n in 0..100 {
        rig.add(&format!("s{n}"), r#""at":"2027-01-01T12:00:00Z""#);
    }
    rig.tick("2027-01-01T12:00:00Z");
    assert_eq!(rig.queued().len(), 100);
}

/// Sleep stops the monotonic clock, not the wall clock `omq status` reads.
#[test]
fn the_first_tick_after_a_sleep_touches_the_heartbeat() {
    let mut rig = Rig::new();
    rig.tick("2027-01-01T12:00:00Z");
    rig.tick("2027-01-01T12:10:00Z");
    let heartbeat = modified(&rig.spool.heartbeat()).unwrap();
    assert_eq!(heartbeat, Some(at("2027-01-01T12:10:00Z")));
}

#[test]
fn after_a_long_gap_one_shots_wait_and_cron_doesnt() {
    let mut rig = Rig::new();
    rig.heartbeat("2027-01-01T12:00:00Z");
    rig.every_five("cron", "2027-01-01T12:00:00Z");
    rig.add("before", r#""at":"2027-01-01T11:59:00Z""#);
    rig.add("inside", r#""at":"2027-01-03T12:00:00Z""#);
    rig.add("after", r#""at":"2027-01-20T12:01:00Z""#);
    rig.tick("2027-01-20T12:00:00Z");
    assert_eq!(
        rig.queued(),
        ["2027-01-01T11:59:00Z", "2027-01-20T12:00:00Z"]
    );

    // The hold is on disk, and doesn't keep later ones.
    rig.finish_all();
    rig.restart();
    rig.tick("2027-01-20T12:01:00Z");
    assert_eq!(rig.queued(), ["2027-01-20T12:01:00Z"]);

    rig.finish_all();
    files::truncate(&rig.spool.clock_ack()).unwrap();
    rig.tick("2027-01-20T12:02:00Z");
    assert_eq!(rig.queued(), ["2027-01-03T12:00:00Z"]);
    assert!(!rig.spool.clock_hold().exists());
    assert!(!rig.spool.clock_ack().exists());
}

#[test]
fn a_wrong_future_clock_loses_no_one_shot() {
    let mut rig = Rig::new();
    rig.heartbeat("2027-01-01T12:00:00Z");
    rig.add("reminder", r#""at":"2027-06-01T12:00:00Z""#);
    rig.tick("2030-01-01T00:00:00Z");
    assert_eq!(rig.queued(), [] as [std::string::String; 0]);
    rig.tick("2027-01-01T12:01:00Z");
    assert!(!rig.spool.clock_hold().exists());
    rig.heartbeat("2027-06-01T11:59:50Z");
    rig.restart();
    rig.tick("2027-06-01T12:00:00Z");
    assert_eq!(rig.queued(), ["2027-06-01T12:00:00Z"]);
}

#[test]
fn a_removed_schedule_never_fires_and_a_crash_midway_is_finished() {
    let mut rig = Rig::new();
    rig.add("s", r#""at":"2027-01-01T12:00:00Z""#);
    files::truncate(&rig.spool.schedule_remove("s")).unwrap();
    rig.tick("2027-01-01T12:00:00Z");
    assert_eq!(rig.queued(), [] as [std::string::String; 0]);
    let done = rig.spool.schedules_done();
    let state: ScheduleState = files::read_json(&done.join("s.state")).unwrap().unwrap();
    assert_eq!(state.ended, Some(Ended::Removed));

    // The request outlived the move: it only goes away.
    files::truncate(&rig.spool.schedule_remove("s")).unwrap();
    rig.tick("2027-01-01T12:00:01Z");
    assert!(!rig.spool.schedule_remove("s").exists());
    assert!(done.join("s.json").exists());
}

#[test]
fn damaged_files_stop_only_themselves() {
    let mut rig = Rig::new();
    fs::write(rig.spool.schedule_file("bad"), "{").unwrap();
    let bad = rig.spool.queue().join("bad-job");
    fs::create_dir(&bad).unwrap();
    fs::write(bad.join("job.json"), "{").unwrap();
    let id = uuid::Uuid::now_v7().to_string();
    let running = rig.spool.run().join(&id);
    let job = br#"{"command":{"executable":"/bin/true","workingDirectory":"/"}}"#;
    let (mut job, _) = Job::from_document(job).unwrap();
    job.id.clone_from(&id);
    fs::create_dir(&running).unwrap();
    fs::write(running.join("job.json"), files::json(&job).unwrap()).unwrap();
    fs::write(running.join("status.json"), "{").unwrap();

    rig.every_five("good", "2027-01-01T12:00:00Z");
    rig.tick("2027-01-01T12:05:00Z");
    assert_eq!(rig.queued(), ["2027-01-01T12:05:00Z"]);
    let mut aside = files::names(&rig.spool.bad()).unwrap();
    aside.sort();
    let mut expected = vec![id, "bad-job".to_owned()];
    expected.sort();
    assert_eq!(aside, expected);
}

#[test]
fn old_history_goes_but_not_while_the_clock_is_in_doubt() {
    let mut rig = Rig::new();
    let old = rig.spool.done().join("2027-01-01");
    let recent = rig.spool.done().join("2027-02-01");
    fs::create_dir(&old).unwrap();
    fs::create_dir(&recent).unwrap();
    rig.heartbeat("2027-01-02T00:00:00Z");
    rig.tick("2027-02-10T00:00:00Z");
    assert!(old.exists());
    files::truncate(&rig.spool.clock_ack()).unwrap();
    rig.tick("2027-02-10T00:00:01Z");
    assert!(!old.exists());
    assert!(recent.exists());
}

#[test]
fn a_one_shot_removed_early_is_remembered_past_its_instant() {
    let mut rig = Rig::new();
    let far = now() + minutes(400 * 24 * 60);
    rig.add("s", &format!(r#""at":"{}""#, minute(far)));
    files::truncate(&rig.spool.schedule_remove("s")).unwrap();
    rig.engine.tick(now()).unwrap();
    let file = rig.spool.schedules_done().join("s.json");
    rig.engine
        .prune_schedules(far + minutes(89 * 24 * 60))
        .unwrap();
    assert!(file.exists());
    rig.engine
        .prune_schedules(far + minutes(91 * 24 * 60))
        .unwrap();
    assert!(!file.exists());
}

#[test]
fn a_cron_removed_long_after_it_was_added_is_kept_90_days() {
    let mut rig = Rig::new();
    let created = now();
    rig.every_five("s", &minute(created).to_string());
    let removed = created + minutes(200 * 24 * 60);
    files::truncate(&rig.spool.schedule_remove("s")).unwrap();
    rig.engine.tick(removed).unwrap();
    let file = rig.spool.schedules_done().join("s.json");
    assert!(file.exists());
    rig.engine
        .prune_schedules(removed + minutes(91 * 24 * 60))
        .unwrap();
    assert!(!file.exists());
}

#[test]
fn a_damaged_clock_hold_keeps_one_shots_until_acknowledged() {
    let mut rig = Rig::new();
    fs::write(rig.spool.clock_hold(), "{").unwrap();
    rig.every_five("cron", "2027-01-01T12:00:00Z");
    rig.add("late", r#""at":"2027-01-01T11:00:00Z""#);
    rig.tick("2027-01-01T12:05:00Z");
    assert_eq!(rig.queued(), ["2027-01-01T12:05:00Z"]);
    files::truncate(&rig.spool.clock_ack()).unwrap();
    rig.tick("2027-01-01T12:05:01Z");
    assert_eq!(rig.queued().len(), 2);
}

#[test]
fn an_answer_to_an_earlier_hold_doesnt_release_the_next() {
    let mut rig = Rig::new();
    files::truncate(&rig.spool.clock_ack()).unwrap();
    rig.heartbeat("2027-01-01T12:00:00Z");
    rig.add("inside", r#""at":"2027-01-03T12:00:00Z""#);
    rig.tick("2027-01-20T12:00:00Z");
    rig.tick("2027-01-20T12:00:01Z");
    assert_eq!(rig.queued(), [] as [std::string::String; 0]);
    assert!(rig.spool.clock_hold().exists());
}

#[test]
fn a_job_that_cant_be_read_for_now_waits() {
    let mut rig = Rig::new();
    let document = br#"{"command":{"executable":"/bin/true","workingDirectory":"/"}}"#;
    let (job, _) = Job::from_document(document).unwrap();
    rig.spool.enqueue(&job, None).unwrap();
    let dir = rig.spool.queue().join(&job.id);
    // Even root can't read a directory as a file.
    fs::rename(dir.join("job.json"), dir.join("kept")).unwrap();
    fs::create_dir(dir.join("job.json")).unwrap();
    rig.every_five("good", "2027-01-01T12:00:00Z");
    rig.tick("2027-01-01T12:05:00Z");
    assert!(dir.exists());
    assert_eq!(files::names(&rig.spool.queue()).unwrap().len(), 2);

    fs::remove_dir(dir.join("job.json")).unwrap();
    fs::rename(dir.join("kept"), dir.join("job.json")).unwrap();
    rig.tick("2027-01-01T12:05:01Z");
    assert!(rig.engine.jobs.contains_key(&job.id));
    assert_eq!(files::names(&rig.spool.bad()).unwrap(), [] as [String; 0]);
}

#[test]
fn a_job_stays_put_while_its_supervisor_lives() {
    let mut rig = Rig::new();
    let document = br#"{"command":{"executable":"/bin/true","workingDirectory":"/"}}"#;
    let (job, _) = Job::from_document(document).unwrap();
    rig.spool.enqueue(&job, None).unwrap();
    let finished = rig.spool.run().join(&job.id);
    fs::rename(rig.spool.queue().join(&job.id), &finished).unwrap();
    let status = Outcome::new("COMMAND_SUCCEEDED", "").into_status(None, now());
    fs::write(finished.join("status.json"), files::json(&status).unwrap()).unwrap();
    let damaged = rig.spool.run().join(uuid::Uuid::now_v7().to_string());
    fs::create_dir(&damaged).unwrap();
    fs::write(damaged.join("job.json"), "{").unwrap();

    let locks = [&finished, &damaged].map(|dir| {
        let lock = files::truncate(&dir.join("claim.lock")).unwrap();
        lock.try_lock().unwrap();
        lock
    });
    rig.tick("2027-01-01T12:00:00Z");
    assert!(finished.exists() && damaged.exists());
    drop(locks);
    rig.tick("2027-01-01T12:00:01Z");
    assert!(!finished.exists() && !damaged.exists());
    assert_eq!(files::names(&rig.spool.bad()).unwrap().len(), 1);
    assert!(rig.spool.find_done(&job.id).unwrap().is_some());
}

#[test]
fn a_damaged_finished_job_doesnt_hide_the_others_from_the_history() {
    let mut rig = Rig::new();
    let day = rig.spool.done().join("2027-01-01");
    let status = Outcome::new("COMMAND_SUCCEEDED", "").into_status(None, now());
    let document = br#"{"command":{"executable":"/bin/true","workingDirectory":"/"}}"#;
    let (job, _) = Job::from_document(document).unwrap();
    for (id, spec) in [
        // Older, so it comes first.
        ("0".to_owned(), b"{".to_vec()),
        (job.id.clone(), files::json(&job).unwrap()),
    ] {
        let dir = day.join(&id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("job.json"), spec).unwrap();
        fs::write(dir.join("status.json"), files::json(&status).unwrap()).unwrap();
    }
    // Left by the Finder.
    fs::write(rig.spool.done().join(".DS_Store"), "").unwrap();
    rig.engine.log_finished_jobs().unwrap();
    let history = fs::read_to_string(rig.spool.history()).unwrap();
    assert!(history.contains(&job.id));
    assert_eq!(files::names(&rig.spool.bad()).unwrap(), ["0"]);
}

#[test]
fn a_schedule_that_cant_be_dealt_with_doesnt_stop_the_others() {
    let mut rig = Rig::new();
    // Its state can't be read, nor replaced by a file.
    rig.add("a", r#""at":"2027-01-01T12:00:00Z""#);
    fs::create_dir(rig.spool.schedule_state("a")).unwrap();
    files::truncate(&rig.spool.schedule_remove("a")).unwrap();
    rig.every_five("b", "2027-01-01T12:00:00Z");
    rig.tick("2027-01-01T12:05:00Z");
    // Removed, so it doesn't fire either.
    assert_eq!(rig.queued(), ["2027-01-01T12:05:00Z"]);
}

#[test]
fn a_one_shot_that_ran_cant_be_added_again() {
    let mut rig = Rig::new();
    let when = r#""at":"2027-01-01T12:00:00Z""#;
    rig.add("s", when);
    rig.tick("2027-01-01T12:00:00Z");
    rig.finish_all();
    let document = format!(
        r#"{{"scheduleId":"s","command":{{"executable":"/bin/true","workingDirectory":"/"}},{when}}}"#
    );
    let again = Schedule::from_document(document.as_bytes()).unwrap();
    let error = rig.spool.add_schedule(&again).unwrap_err();
    assert!(error.to_string().contains("already ran"), "{error}");
}

#[test]
fn a_running_job_that_cant_be_read_still_counts_as_its_schedules() {
    let mut rig = Rig::new();
    rig.every_five("s", "2027-01-01T12:00:00Z");
    rig.every_five("other", "2027-01-01T12:05:00Z");
    rig.tick("2027-01-01T12:05:00Z");
    let id = files::names(&rig.spool.queue()).unwrap().remove(0);
    // It runs; a new loop starts and can't read its spec just now.
    let running = rig.spool.run().join(&id);
    fs::rename(rig.spool.queue().join(&id), &running).unwrap();
    let lock = files::truncate(&running.join("claim.lock")).unwrap();
    lock.try_lock().unwrap();
    fs::remove_file(running.join("job.json")).unwrap();
    fs::create_dir(running.join("job.json")).unwrap();
    rig.restart();
    rig.tick("2027-01-01T12:10:00Z");
    // Only the other one's.
    assert_eq!(rig.queued(), ["2027-01-01T12:10:00Z"]);
    assert_eq!(
        rig.state("s").last_skipped_at,
        Some(at("2027-01-01T12:10:00Z"))
    );
}

#[test]
fn troubles_are_told_until_they_are_over() {
    let mut rig = Rig::new();
    let queue = rig.spool.queue();
    let away = queue.with_file_name("away");
    rig.add("s", r#""at":"2027-01-01T12:00:00Z""#);
    fs::rename(&queue, &away).unwrap();
    rig.tick("2027-01-01T12:00:00Z");
    let told: Troubles = files::read_json(&rig.spool.troubles()).unwrap().unwrap();
    let told: Vec<String> = told.troubles.into_iter().collect();
    assert!(
        told.len() == 1 && told[0].starts_with("schedule s: "),
        "{told:?}"
    );

    fs::rename(&away, &queue).unwrap();
    rig.tick("2027-01-01T12:00:01Z");
    assert!(!rig.spool.troubles().exists());
    assert_eq!(rig.queued(), ["2027-01-01T12:00:00Z"]);
}
