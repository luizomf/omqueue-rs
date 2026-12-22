#!/bin/sh
# A command that omq may not signal (as with sudo) ends as unknown, and the
# queue goes on. Needs root and OMQ (the binary): `just check-linux` has both.
set -eu
fail() { echo "unkillable: $1" >&2; exit 1; }

adduser -D tester
install -d -o tester -m 700 /home/tester/state
# A command of `tester` that becomes root's, as sudo does.
install -m 4755 "$(command -v perl)" /usr/local/bin/perl-as-root
echo '$< = 0; $> = 0; print "$<\n"; close STDOUT; sleep 60' >/usr/local/lib/stay.pl
cat >/usr/local/bin/omq-as-tester <<END
#!/bin/sh
exec su tester -s /bin/sh -c 'export USER=tester LOGNAME=tester XDG_STATE_HOME=/home/tester/state; exec "\$0" "\$@"' -- "$OMQ" "\$@"
END
chmod 755 /usr/local/bin/omq-as-tester

omq-as-tester run &
sleep 1
echo '{"label":"stays","concurrencyKey":"k","timeoutMs":1000,"command":{"executable":"/usr/local/bin/perl-as-root","arguments":["/usr/local/lib/stay.pl"],"workingDirectory":"/"}}' |
    omq-as-tester submit - >/dev/null
echo '{"label":"next","concurrencyKey":"k","command":{"executable":"/bin/true","workingDirectory":"/"}}' |
    omq-as-tester submit - >/dev/null
tries=0
until omq-as-tester ls --label next --json | grep -q '"state":"succeeded"'; do
    tries=$((tries + 1))
    [ $tries -lt 40 ] || { omq-as-tester ls; fail "the next job never ran"; }
    sleep 1
done
omq-as-tester ls --label stays --json | grep -q '"termination_unconfirmed"' || {
    omq-as-tester ls --label stays --json
    fail "it isn't unknown"
}
pgrep -f stay.pl >/dev/null || fail "the command could be killed: the test shows nothing"
echo "unkillable: ok"
