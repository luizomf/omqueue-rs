#!/bin/sh
# A full disk refuses new jobs, keeps the ending of the one that runs, and is
# over once there is space. Needs OMQ (the binary) and a small filesystem on
# /state: `just check-linux` provides both.
set -eu
export HOME=/state USER=root LOGNAME=root XDG_STATE_HOME=/state XDG_CONFIG_HOME=/state/config

fail() { echo "full disk: $1" >&2; exit 1; }
submit() {
    printf '{"label":"%s","command":{"executable":"/bin/sh","arguments":["-c","%s"],"workingDirectory":"/"}}' \
        "$1" "$2" | "$OMQ" submit -
}

"$OMQ" run &
loop=$!
trap 'kill $loop' EXIT
sleep 1
submit across 'sleep 4; exit 5' >/dev/null
sleep 2
dd if=/dev/zero of=/state/fill bs=1M 2>/dev/null || true
if submit refused true 2>/dev/null; then fail "a job was accepted"; fi
if "$OMQ" status >/dev/null; then fail "status calls it healthy"; fi
sleep 4
kill -0 $loop || fail "the loop died"
rm /state/fill
# The supervisor tries again every few seconds.
tries=0
until "$OMQ" ls --label across --json | grep -q '"exitCode":5'; do
    tries=$((tries + 1))
    [ $tries -lt 20 ] || fail "the ending was lost"
    sleep 1
done
"$OMQ" status || fail "it didn't recover"
[ "$("$OMQ" ls | wc -l)" -eq 1 ] || fail "the refused job is there"
echo "full disk: ok"
