//! The real binary, from outside.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking"
)]

mod chaos;
mod common;
/// Crash points exist only in debug builds.
#[cfg(debug_assertions)]
mod crashes;
mod jobs;
