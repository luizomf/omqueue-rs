#!/bin/sh
# Runs inside the demo's container: a queue of its own, then the recording.
# The gif goes to stdout, everything else to stderr.
set -eu
exec 3>&1 1>&2
omq run &
printf '#!/bin/sh\necho "12 photos, 340 MB"\n' >backup.sh
chmod +x backup.sh
tries=0
until omq status; do
	tries=$((tries + 1))
	[ "$tries" -lt 25 ] || exit 1
	sleep 0.2
done
vhs /demo/demo.tape
cat /tmp/demo.gif >&3
