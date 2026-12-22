//! The loop's and the supervisors' log: `omq.log`, one line per event.

use std::fs;
use std::io::Write as _;

use crate::files;
use crate::model::now;
use crate::spool::Spool;

const MAX_BYTES: u64 = 1024 * 1024;

/// Appends one line. Logging never stops the work, so errors go to stderr.
pub fn line(spool: &Spool, message: &str) {
    let text = format!("{} {}\n", now(), message.replace('\n', " | "));
    let written = files::append(&spool.log()).and_then(|mut file| file.write_all(text.as_bytes()));
    if let Err(error) = written {
        eprint!("omq: cannot log ({error}): {text}");
    }
}

/// Keeps one previous log. Only the loop rotates.
pub fn rotate(spool: &Spool) {
    let log = spool.log();
    if fs::metadata(&log).is_ok_and(|meta| meta.len() > MAX_BYTES) {
        // Best effort: a log that can't rotate keeps growing, and still works.
        let _ = fs::rename(&log, log.with_extension("log.1"));
    }
}
