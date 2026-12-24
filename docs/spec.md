# omq: behaviour

One user, one host, one queue. `omq run` is a loop that starts jobs and fires
schedules; every other command reads the state directory or adds a file to it.

## Promises

1. An accepted job survives a crash, a restart and a reboot. "Accepted" is
   printed only after the job is on disk (file and directory synced).
2. A job that may have started is never started again by omq. If its end can't
   be known, it ends `unknown`.
3. One job per schedule occurrence, whatever the clock or the loop does.
4. A crash, restart or upgrade of the loop doesn't touch running jobs.
5. A job ends when its whole process group is gone, not when its first process
   exits. A process that leaves the group (`setsid`) is outside the job.

## State directory

`${XDG_STATE_HOME:-~/.local/state}/omq`, or `omq-NAME` with
`OMQ_INSTANCE=NAME` (a second, independent queue: tests, trials). Directories
are 0700, files 0600. It is private to `omq`: read it through the commands.

```text
tmp/                    writers build here, then rename into place
queue/<id>/             waiting: job.json, stdin?, cancel?
run/<id>/               claimed: + claim.lock, tmpdir, pid, out, err, status.json
done/<yyyy-mm-dd>/<id>/ finished, by UTC day; kept 30 days
bad/<id>/               a job omq can't read, set aside once
schedules/<id>.json     an active schedule; <id>.state, <id>.remove?
schedules/done/         fired one-shots and removed schedules; kept 90 days, and
                        a removed one-shot 90 days past its `at`
history.tsv             one line per finished job, forever
clock-hold              one-shots held after a long clock gap
heartbeat               touched every 10 s by the loop
troubles                what the last tick couldn't do, for `omq status`
loop.lock               held by the loop: one per state directory
omq.log                 the loop's log, rotated at 1 MiB
```

Every JSON file has `"v": 1`. A new version reads the previous one's files.

Ids are UUIDv7. A schedule's job gets a v7-shaped id made from the occurrence
minute and a hash of (schedule id, minute), so the same occurrence always has
the same id.

## Jobs

States: `queued`, `running`, then one of `succeeded`, `failed`, `cancelled`,
`unknown`.

| State | `outcome.code` |
|---|---|
| succeeded | `COMMAND_SUCCEEDED` |
| failed | `COMMAND_EXITED_NONZERO`, `COMMAND_TERMINATED_BY_SIGNAL`, `COMMAND_START_FAILED`, `EXECUTION_TIMED_OUT`, `OUTPUT_LIMIT_EXCEEDED` |
| cancelled | `CANCELLATION_CONFIRMED` |
| unknown | `EXECUTION_OUTCOME_UNKNOWN`, `outcome.reason` one of `host_reboot`, `supervisor_lost`, `termination_unconfirmed` |

**Order.** Oldest id first; a job waits while its concurrency key is running or
the capacity (default 2) is used up. A waiting job doesn't block the ones
behind it.

**Environment.** `HOME`, `USER`, `LOGNAME`, `PATH`
(`/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`), `TMPDIR`,
`TMP` and `TEMP` (a private `/tmp/omq-…`, removed when the job ends),
`OMQ_JOB_ID` and `OMQUEUE_JOB_ID`; `OMQ_INSTANCE` when set. Nothing else, and
nothing from the submitting shell. The command is an argument vector: no shell
runs. The soft limit on open files is raised towards the hard one, since service
managers start the loop with a low one.

**Input and output.** The command reads its `stdin` document (or nothing) and
writes to plain files. Output over 64 MiB stops the job.

**Timeout and cancel.** SIGTERM to the process group, 10 s, SIGKILL. The
timeout counts awake time only. If the command ended before the signal, its own
result stands. A group still alive 10 s after SIGKILL ends `unknown`
(`termination_unconfirmed`) and frees its slot and key. So does one that `omq`
may not signal, such as a command run through `sudo`.

## Running a job

- **Claim** (loop): rename `queue/<id>` to `run/<id>` and sync both
  directories; open and `flock` `claim.lock`; start `omq supervise` with that
  file as its standard input, so the lock passes without a gap and dies with
  the supervisor.
- **Supervisor** (own session): ends the job if it was cancelled meanwhile;
  makes the `TMPDIR`, with a random name noted in `tmpdir`; starts `omq
  exec-job` in a new process group, with a pipe as its standard input; writes
  `pid` (pid, start time, boot id) and syncs it; sends one byte down the pipe.
- **`exec-job`** waits for that byte, then opens the job's input, changes
  directory and becomes the command. Without the byte (the supervisor died) it
  exits. So a command never runs without a recorded identity, and "no `pid`"
  means "never started".
- When the first process has exited and the group is empty (`ESRCH`, or only
  zombies left, seen twice), the supervisor writes `status.json`, retrying while the disk is
  full, and removes the `TMPDIR`.
- **Finish** (loop): rename to `done/`, append to `history.tsv`, mark the job
  `logged`. Not before the supervisor has ended, and with it the lock: until then
  the directory is its. A line that couldn't be written is tried again every
  hour and at the next start.

A job that can't be read stays where it is and is tried again; one whose files
make no sense goes to `bad/`. Neither stops the others, nor does a schedule that
can't fire; `omq status` lists them.

### Recovery

For a `run/<id>`, first match wins:

| Seen | Result |
|---|---|
| `claim.lock` held | the supervisor is alive: wait |
| `status.json` | it ended: finish it |
| no `pid` | never started: back to `queue/` |
| `pid` from another boot | `unknown`, `host_reboot` |
| first process alive (pid and start time match) | wait for it, up to the job's timeout or 24 h; a cancel signals that process only; then `unknown`, `supervisor_lost` |
| otherwise | `unknown`, `supervisor_lost` |

## Schedules

A one-shot has `at` (a whole UTC minute). A recurring one has `cron` and an
IANA `timeZone`.

- **Cron:** five numeric fields: lists, ranges, `*`, and steps on `*` or a
  range; 7 is Sunday. When neither day field starts with `*`, either may match;
  otherwise both must.
- **Daylight saving:** a local minute that doesn't exist never fires; one that
  happens twice fires the first time.
- **Late:** the loop looks from the last accounted minute (the frontier) to
  now and fires once, for the newest due minute, however many were missed. A new
  schedule starts at the minute it was added.
- **Overlap:** while a job of the schedule is queued or running, a due minute
  is skipped and recorded.
- **Clock going back:** minutes already accounted don't fire again. A frontier
  more than an hour ahead of now is reset, so a wrong future clock can't
  freeze a schedule; the fixed ids still prevent a repeat.
- **Clock jumping ahead more than 7 days** (or a host off that long): cron
  fires as usual, but one-shots that came due inside the gap wait for
  `omq ack-clock`, and `omq status` says so. If the clock goes back, the hold
  goes away. If `clock-hold` is damaged, every one-shot due by then waits.

The loop starts nothing below 256 MiB of free disk.

## Commands

Exit codes: 0 done, 1 failed, 2 wrong usage or an invalid document, 3 no such job
or schedule.

```text
omq run                          the loop
omq submit FILE|- [--json]       accept a job document
omq submit [OPTIONS] -- COMMAND [ARGUMENT…]
omq schedule-add FILE|- [--json] accept a schedule document
omq schedule-add --cron EXPRESSION [--tz ZONE] [OPTIONS] -- COMMAND [ARGUMENT…]
omq schedule-add --at TIME [--tz ZONE] [OPTIONS] -- COMMAND [ARGUMENT…]
omq ls [--label L] [--key K] [--state S,…] [--since DURATION] [--limit N] [--json]
omq list …                       the same as ls
omq show ID [--json]
omq logs ID [-f] [--err]         stdout and stderr to their own streams; -f ends with the job
omq cancel ID
omq schedules [--all] [--label L] [--json]
omq export SCHEDULE_ID           its schedule document
omq unschedule SCHEDULE_ID
omq status [--json]              exit 0 healthy, 1 not
omq ack-clock
omq install | uninstall          the launchd agent or systemd user unit
```

`supervise` and `exec-job` are internal.

**A command after `--`** becomes the document it stands for. `OPTIONS` are
`--label`, `--key`, `--timeout` (`90s`, `10m`), `--dir` (default: the current
directory) and `--json`. The program is looked up in the caller's `PATH` and
stored as an absolute path; the job itself still gets the fixed one. `--tz`
defaults to the host's zone. `--at` is a local time (`2027-01-31 18:00`) or has
an offset of its own, and must not have passed. Paths must be UTF-8.

Without `--json`, `submit` and `schedule-add` warn on standard error when no
loop is running. `ls` and `schedules` show the label in quotes, or else the
command.

**`install`** copies the running program to `~/.local/bin/omq`, writes the unit
and restarts the loop. It ends by saying what is left to the user: lingering, or
the `PATH`. **`uninstall`** removes the unit; the state and the program stay.

On macOS, privacy permissions (files in Desktop, network volumes) belong to the
program launchd starts, so every job uses those of `omq`, and macOS knows `omq`
by its signature. An unsigned build is a new program each time. Sign every build
with the same certificate and identifier before `omq install`, as
`scripts/sign-mac` does, and the permissions stay; `install` refuses to replace
a signed `omq` with one that doesn't meet its signature's requirement. Instances
share the file, and there a running loop starts its next job with the new one:
install every instance after an upgrade.

### Job document

```json
{
  "label": "nightly report",
  "concurrencyKey": "reports",
  "command": {
    "executable": "/usr/bin/env",
    "arguments": ["true"],
    "workingDirectory": "/home/me"
  },
  "stdin": "text for the command",
  "timeoutMs": 120000
}
```

Only `command` is required; `executable` and `workingDirectory` are absolute.
A document is at most 4 MiB. A label is nonblank, at most 256 bytes. Unknown
fields are errors.

`submit` prints `{"jobId":"…","state":"queued"}` with `--json`, else
`accepted <id>`.

### Schedule document

The job document plus either `"at": "2027-01-01T12:00:00Z"` or
`"cron": "15 5 * * *"` with `"timeZone": "America/Sao_Paulo"`. Two optional
fields serve imports: `scheduleId` (1-200 of `A-Za-z0-9_-`; an id in use is an
error, and so is a one-shot that already ran) and `frontier` (the last accounted
minute).

`schedule-add` prints `{"scheduleId":"…"}` with `--json`, else
`scheduled <id>`.

### Job JSON

`ls --json` prints `{"jobs":[…]}`, newest first, 25 by default. `show --json`
prints one job.

```json
{
  "jobId": "019b…",
  "state": "failed",
  "label": "nightly report",
  "concurrencyKey": "reports",
  "createdAt": "2027-01-01T12:00:00.123Z",
  "startedAt": "2027-01-01T12:00:01.001Z",
  "finishedAt": "2027-01-01T12:00:02.500Z",
  "origin": {
    "kind": "schedule",
    "scheduleId": "…",
    "scheduledAt": "2027-01-01T12:00:00Z",
    "localMinute": "2027-01-01T09:00",
    "timeZone": "America/Sao_Paulo",
    "latenessMs": 123
  },
  "timeoutMs": 120000,
  "outcome": {
    "code": "COMMAND_EXITED_NONZERO",
    "reason": null,
    "exitCode": 1,
    "exitSignal": null,
    "diagnostic": "Command exited with status 1."
  }
}
```

A manual job's origin is `{"kind":"manual"}`. Missing values are `null`. `show`
adds `command`, `stdin` (text or `null`), `stdinBytes`, and `output`:
`{"stdout":{"path":"…","bytes":0},"stderr":{…}}`.

`--since` keeps unfinished jobs and those that finished since. `cancel` fails
(exit 1) on a job that has ended. `logs` exits 0 however the job ended.
`unschedule` on an ended schedule does nothing. `export` works for every
schedule `schedules --all` lists.

### Schedule JSON

`schedules --json` prints `{"schedules":[…]}`: `scheduleId`, `label`,
`status` (`enabled`; with `--all` also `completed` and `removed`), `cron` or
`at`, `timeZone`, `concurrencyKey`, `timeoutMs`, `command`, `createdAt`,
`frontier` (the newest occurrence fired or skipped), `lastSkippedAt`, `held`.

A schedule whose file is damaged doesn't hide the others: `schedules` lists
those, names that file on standard error and exits 1, whatever the `--label`.
After `unschedule` only `--all` still finds it, in `schedules/done/`, until it
is pruned or deleted.

### Status JSON

`healthy`, `problems` (a list of sentences), `loopRunning`, `heartbeatAgeMs`,
`queued`, `running`, `oldestQueuedAgeMs`, `unknown24h`, `bad`, `clockHold`,
`freeDiskBytes`, `capacity`, `version`. An `unknown` job doesn't make the queue
unhealthy.
