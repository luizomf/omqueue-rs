# omq

**A job queue and scheduler for your own machine.** Hand it a command and it
runs in the background, now, at a set time or on a cron schedule, on macOS and
Linux. Jobs and schedules survive a crash, an upgrade and a reboot.

![omq runs a command in the background, shows what it printed, and fires a schedule](demo/demo.gif)

One program, plain files in one directory, no server, no root.

## Why not cron?

| | cron | systemd timers | omq |
|---|---|---|---|
| macOS and Linux | yes | Linux | yes |
| A time missed while the machine was off or asleep | lost | runs late, with `Persistent=true` | runs late, once |
| The last run is still going | starts another | skips that time | skips that time |
| What a run printed, and how it ended | mailed, if you set up mail | in the journal | `omq logs`, `omq ls` |
| "Run this now, after the others" | no | `systemd-run`, but no queue | what it's for |
| To add one | a line in `crontab -e` | two files | one command |

On a Mac, launchd catches up after sleep but not after a shutdown, and wants a
plist file per job.

Stay with what you have if it already does what you need: it came with
the system. omq is for one user on one machine: no cluster, no retries, no web
page. **A job that may have started never runs again by itself**, so if the
power goes in the middle of one, omq says it doesn't know how it ended and
leaves the next step to you.

## Install

You need [Rust](https://rustup.rs) 1.93 or newer (`cargo --version`), git and a C
compiler (`gcc` on Linux; macOS offers both when you first run `git`). On Linux
it runs under systemd. As yourself, without sudo:

```sh
git clone https://github.com/luizomf/omqueue-rs && cd omqueue-rs
cargo build --release --locked
./target/release/omq install
```

That copies the program to `~/.local/bin/omq` and starts a service of your own
user. It ends by telling you if something is left to do, such as adding
`~/.local/bin` to your `PATH`.

On a Mac, if your jobs will touch Desktop, Documents, Downloads or other
protected places, sign it too, in place of the last line
([why](#macos-permissions)):

```sh
scripts/sign-mac target/release/omq && ./target/release/omq install
```

## Your first job

```sh
omq submit -- echo hello
omq ls
```

`submit` prints the job's id, and `ls` shows how it went. With the id:

```sh
omq logs ID       # what it printed; -f follows it
omq show ID       # everything about it
omq cancel ID     # stop it
```

If it failed, `logs` has the error it printed and `show` its exit code.

Everything after `--` is the command, in the directory you are in. For pipes,
`&&` or `~`, ask for a shell:

```sh
omq submit --label count --timeout 1m -- sh -c 'ls ~ | wc -l'
```

Two jobs run at a time. Jobs with the same `--key` run one after the other.

**A job doesn't see your shell's environment**: no aliases, no variables, and a
short `PATH` (Homebrew and the system's directories). If a command works in your
terminal and not here, that's why: start it through your own shell, as in
`omq submit -- "$SHELL" -ic 'my-command'` (bash then grumbles about job control:
ignore it).

## Your first schedule

```sh
omq schedule-add --label tick --cron '* * * * *' -- date
omq schedules
```

That one runs every minute, starting with this one: look at `omq ls`. To
remove it, `omq unschedule ID`, with the id that `omq schedules` shows.

The five fields are minute, hour, day, month and weekday, in numbers:

```sh
omq schedule-add --cron '30 9 * * 1-5' -- echo stand-up      # 9:30, Monday to Friday
omq schedule-add --at '2027-01-31 18:00' -- echo party       # once
```

Times are local; `--tz Europe/Lisbon` says otherwise.

## After a reboot

- **Linux:** omq stops when you log out and starts when you log in, as every
  user service does. `sudo loginctl enable-linger "$USER"` makes it start at boot
  and stay.
- **macOS:** it starts when you log in.

Then waiting jobs run, a schedule that missed its time fires once, and a job
that was running ends as `unknown`.

## Is it working?

`omq status` says so, or says what's wrong. How many jobs run together is the
one setting, in `~/.config/omq/config.json`, read when the service starts
(`omq install` restarts it):

```json
{ "capacity": 4 }
```

## Upgrade

```sh
git pull && cargo build --release --locked && ./target/release/omq install
```

Running jobs go on. If you signed it on a Mac, sign the new build too:

```sh
git pull && cargo build --release --locked && scripts/sign-mac target/release/omq && ./target/release/omq install
```

## Uninstall

```sh
omq uninstall
rm ~/.local/bin/omq
rm -r ~/.local/state/omq    # jobs, schedules and output
```

The first line alone stops omq and keeps your schedules: `omq install` brings
them back. Three more things are there only if you made them:

```sh
rm -r ~/.config/omq                              # your settings
sudo loginctl disable-linger "$USER"             # Linux: if nothing else of yours needs it
rm -r ~/Library/Application\ Support/omq         # macOS: the signing certificate
```

## macOS permissions

macOS asks before a program reads places such as Desktop, and it asks in the
name of `omq`, whatever the job runs. It knows `omq` by its signature, and a
plain build gets a new one each time, so every upgrade would ask again, in a
dialog your job waits behind. `scripts/sign-mac` signs each build with a
certificate of your own, which it makes the first time and keeps, with its
password, in `~/Library/Application Support/omq/signing`. Nothing leaves your Mac.

## More

- [How it behaves](docs/spec.md): every promise, state, file and command, the
  JSON output, and the job documents that programs can submit
- [Working on it](AGENTS.md)

omq is the smaller successor of [OMQueue](https://github.com/luizomf/omqueue).
AI agents wrote the code and the documentation, and no human has reviewed them.
It runs the author's own machines. Found a security problem? Please
[report it in private](https://github.com/luizomf/omqueue-rs/security/advisories/new).

## License

Copyright (C) 2026 Otávio Miranda. [AGPL-3.0-or-later](LICENSE): if you
distribute a modified version, or run one as a service for others over a
network, you must offer its source under the same license.
