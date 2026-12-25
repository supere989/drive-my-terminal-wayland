#!/bin/bash
# Show an input-director seat full screen on one monitor, or put it away again.
#
#   seat-monitor.sh pin SEAT [leftmost|rightmost|MONITOR]   default: leftmost
#   seat-monitor.sh unpin SEAT                              minimize it; the seat keeps running
#   seat-monitor.sh status SEAT
#
# Works on seats started with a window (`input-director session start NAME --display ...`).
# A headless seat has no window, so it must be restarted that way first.
# The window is live: your mouse and keyboard act on the seat while you are over it.
# Pinning resizes the seat to the monitor, so take a new screenshot before clicking by coordinates.
# Uses a one-shot KWin script on the operator's desktop; no KWin settings are changed.
set -euo pipefail

usage() { sed -n '4,6p' "$0" | sed 's/^# *//' >&2; exit 64; }
[[ $# -ge 2 && $# -le 3 ]] || usage
action=$1 seat=$2 monitor=${3:-leftmost}
[[ $action =~ ^(pin|unpin|status)$ && $seat =~ ^[A-Za-z0-9_-]{1,32}$ && $monitor =~ ^[A-Za-z0-9_-]+$ ]] || usage

export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus" # the desktop's KWin, never a seat's
state=$XDG_RUNTIME_DIR/input-director/$seat/session.json
[[ -r $state ]] || { echo "no seat named '$seat' is running" >&2; exit 1; }
read -r pid windowed < <(python3 -c '
import json, sys
s = json.load(open(sys.argv[1]))
print(s["kwin"]["pid"], "yes" if "--wayland-display" in s["kwin"]["cmd"] else "no")' "$state")
kill -0 "$pid" 2>/dev/null || { echo "seat '$seat' is not running" >&2; exit 1; }
[[ $windowed == yes ]] || { echo "seat '$seat' is headless; restart it with --display to pin it" >&2; exit 2; }

name=seat-monitor-$$
js=$(mktemp "$XDG_RUNTIME_DIR/$name-XXXXXX.js")
kwin() { busctl --user call org.kde.KWin "$@"; }
cleanup() {
  local n
  for n in 1 2 3; do kwin /Scripting org.kde.kwin.Scripting unloadScript s "$name-$n" >/dev/null 2>&1 || true; done
  unlink "$js" 2>/dev/null || true
  unlink "$js.run" 2>/dev/null || true
}
trap cleanup EXIT

cat > "$js" <<EOF
const say = (t) => print("$name " + t);
const win = workspace.windowList().find((w) => w.pid === $pid);
const byX = workspace.screens.slice().sort((a, b) => a.geometry.x - b.geometry.x);
const want = "$monitor";
const screen = want === "leftmost" ? byX[0] : want === "rightmost" ? byX[byX.length - 1]
    : byX.find((s) => s.name === want);
const before = workspace.activeWindow;
if (!win) {
    say("error the seat has no window on this desktop");
} else if ("$action" === "pin" && !screen) {
    say("error no monitor named " + want + "; connected: " + byX.map((s) => s.name).join(", "));
} else {
    if ("$action" === "pin") {
        win.minimized = false;
        if (win.output !== screen) {
            win.fullScreen = false;
            workspace.sendClientToScreen(win, screen);
        }
        win.fullScreen = true;
        if (before && before !== win) workspace.activeWindow = before;
    } else if ("$action" === "unpin") {
        win.fullScreen = false;
        win.minimized = true;
    }
    // Report the result a moment later: windows change size and state asynchronously.
    const done = new QTimer();
    done.singleShot = true;
    done.timeout.connect(() => {
        const at = win.output.name;
        const full = win.fullScreen && !win.minimized;
        if ("$action" === "pin" && !(full && at === screen.name)) say("retry not full screen on " + screen.name + " yet");
        else say("ok " + (win.minimized ? "minimized" : full ? "pinned to " + at : "in a window on " + at));
    });
    done.start(300);
}
EOF

since=$(date '+%Y-%m-%d %H:%M:%S')
answer=
for attempt in 1 2 3; do
  run=$name-$attempt
  sed "s/\"$name \"/\"$run \"/" "$js" > "$js.run"
  id=$(kwin /Scripting org.kde.kwin.Scripting loadScript ss "$js.run" "$run" | awk '{print $2}')
  [[ $id =~ ^[0-9]+$ ]] || { echo "the desktop's KWin did not load the script" >&2; exit 1; }
  kwin "/Scripting/Script$id" org.kde.kwin.Script run >/dev/null
  answer=
  for _ in {1..25}; do
    answer=$(journalctl --user --since "$since" -o cat --no-pager | grep -o "$run \(ok\|error\|retry\) .*" | tail -1 || true)
    [[ -n $answer ]] && break
    sleep 0.1
  done
  kwin /Scripting org.kde.kwin.Scripting unloadScript s "$run" >/dev/null 2>&1 || true
  answer=${answer#"$run "}
  [[ $answer == retry\ * ]] || break
done
logger -t seat-monitor -- "action=$action seat=$seat monitor=$monitor attempts=$attempt result=${answer:-no-answer}" || true
case $answer in
  ok\ *) echo "$seat: ${answer#ok }" ;;
  *) echo "$seat: ${answer:-KWin gave no answer}" >&2; exit 1 ;;
esac
