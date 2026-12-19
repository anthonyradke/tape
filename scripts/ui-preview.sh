#!/bin/sh
# Serves app/ui in a normal browser with the fake backend from ui-mock.js.
# Open http://127.0.0.1:8766/?scene=replay|recording|trouble|off|conflict  (&empty=1: no clips, &quality=1: recent dropped frames)
# or /overlay.html with the same options. Put a video at app/ui's side as SAMPLE=path to fill the
# gallery. It has to be a format the browser decodes.
set -e
here=$(cd "$(dirname "$0")" && pwd)
dir=$(mktemp -d)
server=
# The copy goes when this stops, however it's stopped. sh only runs an EXIT trap on a signal that
# is turned into an exit.
trap 'rm -rf "$dir"; [ -z "$server" ] || kill "$server" 2>/dev/null' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP
cp -r "$here/../app/ui/." "$dir/"
cp "$here/ui-mock.js" "$dir/mock.js"
sed -i 's#<script src="shared.js"></script>#<script src="mock.js"></script><script src="shared.js"></script>#' "$dir/index.html" "$dir/overlay.html"
[ -z "${SAMPLE:-}" ] || cp "$SAMPLE" "$dir/sample.mp4"
# In the background with a wait, which a signal interrupts.
python3 -m http.server 8766 --bind 127.0.0.1 --directory "$dir" &
server=$!
wait "$server"
