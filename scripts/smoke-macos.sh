#!/usr/bin/env bash
# One real macOS run of the demo with a window capture.
#
# An SSH session cannot start a WindowServer app directly, so the demo's
# development host is wrapped in a temporary .app whose exec script exports
# the capture variables; `open -n` launches it in the console user's GUI
# session. The script waits for the PNG, then stops the host and the dev
# server.
#
# Exits:
#   0  captured a non-empty PNG
#   1  the run failed (no PNG, the host died, the dev server failed)
#   2  skipped: no GUI session, or the screen is locked (a locked screen
#      fires no display link, so no frame can settle; unlock and rerun)
#
# This is a smoke script, not part of scripts/verify.sh: it needs the
# demo's dev server, the GUI session and a few seconds of a real window.

set -uo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 1

PORT="${SMOKE_PORT:-8899}"
AFTER="${SMOKE_CAPTURE_AFTER:-30}"
HOST_TIMEOUT="${SMOKE_HOST_TIMEOUT:-90}"
DEV_TIMEOUT="${SMOKE_DEV_TIMEOUT:-600}"
OUT_DIR="$PWD/target/verify"
PNG="$OUT_DIR/smoke-macos.png"
APP="$OUT_DIR/smoke-macos.app"
LOG="$OUT_DIR/smoke-macos.log"
DEMO="$PWD/examples/dcc-demo"
HOST="$DEMO/target/debug/nsh-app-nsh-dcc-demo-native-macos-host"

skip() {
    echo "smoke-macos: SKIP: $*"
    exit 2
}

# A locked screen keeps loginwindow in front and fires no display link.
if ioreg -n Root -d1 -a 2>/dev/null | grep -A1 'CGSSessionScreenIsLocked' | grep -q '<true/>'; then
    skip "the console screen is locked; unlock it and rerun"
fi
# The caller is an SSH session, whose launchd domain is "Background" even
# when the console user has a GUI session; ask who owns the console and
# launch through `open`, which reaches the Aqua session.
if [ "$(stat -f%Su /dev/console 2>/dev/null)" != "$(id -un)" ]; then
    skip "no GUI (Aqua) session for this user"
fi

NSH="$(command -v nsh || true)"
if [ -z "$NSH" ]; then
    NSH="$PWD/vendor/nsh/target/debug/nsh"
fi
if [ ! -x "$NSH" ]; then
    echo "smoke-macos: no nsh CLI (build vendor/nsh or put nsh on PATH)" >&2
    exit 1
fi

mkdir -p "$OUT_DIR"
rm -rf "$PNG" "$APP"
: > "$LOG"

cleanup() {
    [ -n "${HOST_PID:-}" ] && kill "$HOST_PID" 2>/dev/null
    [ -n "${DEV_PID:-}" ] && kill "$DEV_PID" 2>/dev/null
    pkill -f "$HOST" 2>/dev/null
    pkill -f "nsh dev --server-only --port $PORT" 2>/dev/null
}
trap cleanup EXIT

# `nsh dev --server-only` serves hosts but builds none, so a checkout that
# never ran a host has no binary. `nsh dev` builds it before it launches:
# start it once and stop as soon as the binary appears.
if [ ! -x "$HOST" ]; then
    echo "smoke-macos: building the dev host (first run)"
    "$NSH" dev --port "$((PORT + 1))" "$DEMO" >>"$LOG" 2>&1 &
    BUILD_PID=$!
    deadline=$((SECONDS + DEV_TIMEOUT))
    while [ "$SECONDS" -lt "$deadline" ] && [ ! -x "$HOST" ]; do
        if ! kill -0 "$BUILD_PID" 2>/dev/null; then
            break
        fi
        sleep 1
    done
    kill "$BUILD_PID" 2>/dev/null
    pkill -f "nsh dev --port $((PORT + 1))" 2>/dev/null
    pkill -f "$HOST" 2>/dev/null
    sleep 2
fi

echo "smoke-macos: starting the dev server on port $PORT"
"$NSH" dev --server-only --port "$PORT" "$DEMO" >>"$LOG" 2>&1 &
DEV_PID=$!

# Wait for the dev server's local ws URL (the first run builds the crate).
URL=""
deadline=$((SECONDS + DEV_TIMEOUT))
while [ "$SECONDS" -lt "$deadline" ]; do
    if grep -q '^→ dev server ws://127.0.0.1:' "$LOG" 2>/dev/null; then
        URL="$(grep '^→ dev server ws://127.0.0.1:' "$LOG" | tail -1 | awk '{print $4}')"
        break
    fi
    if ! kill -0 "$DEV_PID" 2>/dev/null; then
        echo "smoke-macos: the dev server exited" >&2
        tail -20 "$LOG" >&2
        exit 1
    fi
    sleep 1
done
[ -n "$URL" ] || { echo "smoke-macos: the dev server did not start" >&2; exit 1; }
if [ ! -x "$HOST" ]; then
    echo "smoke-macos: the dev host was not built at $HOST" >&2
    exit 1
fi

APP_ID="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["id"])' "$DEMO/nsh.json")"
APP_NAME="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["name"])' "$DEMO/nsh.json")"

mkdir -p "$APP/Contents/MacOS"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>run</string>
  <key>CFBundleIdentifier</key><string>dev.nsh.render.verify.smoke</string>
  <key>CFBundleName</key><string>nsh-render-smoke</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
cat > "$APP/Contents/MacOS/run" <<SH
#!/bin/sh
export NSH_DEV_APP_DIR="$DEMO"
export NSH_RENDER_CAPTURE="$PNG"
export NSH_RENDER_CAPTURE_AFTER="$AFTER"
exec "$HOST" --dev-server "$URL" --name "$APP_NAME (smoke)" --app-id "$APP_ID" \\
  --window-size 900x700 -ApplePersistenceIgnoreState YES
SH
chmod +x "$APP/Contents/MacOS/run"

echo "smoke-macos: launching $APP_NAME via $URL"
open -n "$APP" || { echo "smoke-macos: open failed" >&2; exit 1; }

deadline=$((SECONDS + HOST_TIMEOUT))
while [ "$SECONDS" -lt "$deadline" ]; do
    if [ -s "$PNG" ]; then
        echo "smoke-macos: captured $(wc -c <"$PNG" | tr -d ' ') bytes to $PNG"
        exit 0
    fi
    sleep 1
done
echo "smoke-macos: no capture after ${HOST_TIMEOUT}s (log: $LOG)" >&2
tail -20 "$LOG" >&2
exit 1
