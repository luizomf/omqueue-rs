# Working on omqueue-rs

Everything here is for the public: no private names, hosts, users, domains or
local paths in code, docs, commits, issues or PRs. That includes the e-mail git
puts in a commit (`git config user.email`).

`omq` is a small durable job queue and scheduler for one user on one host
(macOS and Linux). It is the Rust successor of
[omqueue](https://github.com/luizomf/omqueue): same promises, a fraction of the
features. Losing or repeating a job is the worst bug it can have.

## Map

| Path | What it holds |
|---|---|
| `docs/spec.md` | the behaviour: files, states, recovery, commands, JSON. Change it with the code |
| `src/` | one binary; `main.rs` only dispatches |
| `scripts/sign-mac` | signs a build on a Mac, so its permissions survive an upgrade |
| `demo/` | what records the README's demo (`just demo`) |
| `tests/` | black-box tests that run the real binary against a temporary state directory |

## Rules

- Everything durable is a file in the state directory; a restart of the loop is
  its recovery. Only the loop renames or deletes; every other command adds a
  file.
- A job that may have started never runs again by itself.
- No `unsafe`, no async, few dependencies.
- Test observable behaviour. Bug fixes, parsers and recovery rules get their
  test first, and it must fail once.
- A suppressed lint says why, next to it.

## Commands

`just check` before every commit (format, clippy, tests). `just check-linux`
runs the same in a container; a change to processes, locks or units needs both
systems. The oldest Rust that builds it is `rust-version` in `Cargo.toml`, what
the README asks for and CI builds with. Work on a branch, open a PR, squash-merge.
