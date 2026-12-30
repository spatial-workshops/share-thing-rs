#!/bin/bash
# Uses the real app like a person would, on a screen of its own, with a second copy without a window on the other
# side. Saves screenshots.
#
# Usage: scripts/smoke-test.sh APP FOLDER_FOR_SCREENSHOTS
#
# Needs Xvfb, openbox, xdotool, xclip, ImageMagick 6 or later, poppler-utils, dbus-daemon, and Python with dbus and gi.
set -euo pipefail
app=$(realpath "${1:?Usage: scripts/smoke-test.sh APP FOLDER_FOR_SCREENSHOTS}")
mkdir -p "${2:?Usage: scripts/smoke-test.sh APP FOLDER_FOR_SCREENSHOTS}"
shots=$(realpath "$2")
cd "$(dirname "$0")/.."

if [ -z "${SMOKE_TEST_BUS:-}" ]; then
  export SMOKE_TEST_BUS=1
  exec dbus-run-session -- "$0" "$app" "$shots"
fi

cargo build --release --locked --example headless -p sharething-core
headless=$PWD/target/release/examples/headless
work=$(mktemp -d)
export XDG_CACHE_HOME=$work/cache XDG_CONFIG_HOME=$work/config GSK_RENDERER=cairo GTK_A11Y=none LANG=C.UTF-8
export GDK_BACKEND=x11 GTK_USE_PORTAL=0
xvfb=
trap 'kill $(jobs -p) $xvfb 2>/dev/null || true; rm -rf "$work"' EXIT

shot() { import -window root "$shots/$1.png"; }

fail() {
  echo "FAILED: $1" >&2
  shot failure || true
  tail -n 20 "$work"/*.log >&2
  tail -n 1 "$work/peer" >&2
  exit 1
}

# Tries a command for ten seconds.
wait_for() {
  local what=$1
  shift
  for _ in $(seq 100); do
    if "$@" >/dev/null 2>&1; then echo "ok: $what"; return; fi
    sleep 0.1
  done
  fail "$what"
}

# Whether the other side's latest state contains some text.
peer_has() { tail -n 1 "$work/peer" | grep -qF -- "$1"; }
notified() { grep -qF -- "$1" "$work/desktop/notifications"; }
window() { xdotool search --onlyvisible --name '^ShareThing$'; }
no_window() { ! window; }

exec 5< <(exec Xvfb -displayfd 1 -screen 0 1000x760x24 -nolisten tcp 2>/dev/null)
xvfb=$!
read -r number <&5
export DISPLAY=:$number
openbox 2>"$work/openbox.log" &
mkdir "$work/desktop"
python3 scripts/fake-desktop.py "$work/desktop" 2>"$work/desktop.log" &

# They know each other already: the app's data starts out with the other side in it.
mkfifo "$work/commands" "$work/setup"
"$headless" "$work/theirs" 9801 <"$work/commands" >"$work/peer" 2>"$work/peer.log" &
exec 3>"$work/commands"
"$headless" "$work/mine" 9800 <"$work/setup" >"$work/setup-state" 2>"$work/setup.log" &
setup=$!
exec 4>"$work/setup"
echo "add 127.0.0.1:9801" >&4
wait_for "connects" grep -q Online "$work/setup-state"
exec 4>&-
wait "$setup"

"$app" --data-folder "$work/mine" --port 9800 2>"$work/app.log" &
wait_for "shows its window" window
wait_for "reconnects" peer_has '"Online"'
sleep 1
xdotool search --onlyvisible --name '^ShareThing$' windowactivate --sync

# The message field has the keyboard.
xdotool type --delay 20 "Hello from Linux"
xdotool key Return
wait_for "sends a message" peer_has '"Hello from Linux"'

# Files, pasted as from a file manager
convert -size 640x360 gradient:'#0af'-'#fa0' "$work/picture.png"
convert -size 600x400 xc:white -pointsize 60 -draw 'text 60,200 "A document"' "$work/document.pdf"
printf 'def hello(name):\n    print(f"Hello, {name}")\n' >"$work/hello.py"
printf 'file://%s\r\n' "$work/picture.png" "$work/hello.py" | xclip -selection clipboard -t text/uri-list
xdotool key ctrl+v
sleep 1.5
xdotool type --delay 20 "Two files"
shot composing
xdotool key Return
wait_for "sends files" peer_has '/picture.png"'
wait_for "sends all files" peer_has '/hello.py"'

echo "file $work/document.pdf" >&3
echo "text See https://example.com/ for more" >&3
wait_for "receives files" peer_has '"complete":true,"edited":false,"file":null,"mine":true,"text":"See https'
wait_for "stores files" compgen -G "$work/mine/files/*/*/document.pdf"
sleep 2
shot conversation

xdotool key ctrl+f
sleep 0.5
xdotool type --delay 20 "hello"
sleep 1
shot filter
xdotool key ctrl+f

touch "$work/desktop/dark"
sleep 1
shot dark
rm "$work/desktop/dark"

xdotool key ctrl+w
wait_for "closes its window" no_window
echo "text Are you there?" >&3
wait_for "keeps receiving, and notifies" notified "Are you there?"
touch "$work/desktop/click-notification"
wait_for "opens from a notification" window
sleep 0.5
xdotool search --onlyvisible --name '^ShareThing$' windowactivate --sync
xdotool key ctrl+w
wait_for "closes again" no_window
touch "$work/desktop/click-icon"
wait_for "opens from its icon in the panel" window

# The fake desktop has only the parts of the portal that ShareThing uses, and GTK's image loaders warn that they
# can't use their sandbox in a container.
if grep -E "CRITICAL|WARNING|panicked" "$work/app.log" | grep -vE "Cannot get portal|Glycin running without sandbox"; then
  fail "runs without warnings"
fi
echo "Everything works."
