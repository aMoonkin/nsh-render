#!/usr/bin/env bash
# One real browser run of the demo's web target.
#
# Starts the demo's web development host (`nsh run --target web`, which
# builds the web runtime when it is missing or stale), drives a headless
# Chrome over the DevTools protocol, waits for the status panel's frame
# counter to move, and saves a screenshot. Exits non-zero when the page
# never rendered, so a blank page cannot pass.
#
# Requirements: a Chrome/Chromium/Edge binary, python3, and the wasm tool
# chain `nsh run --target web` needs (llvm-ar; see README).
#
# Usage: scripts/smoke-web.sh [--keep]
#   --keep   leave the dev server and the browser running (for debugging)
#
# Environment: SMOKE_WEB_PORT (8792), SMOKE_CDP_PORT (9333),
#              SMOKE_WEB_WAIT (20 seconds for frames to appear).

set -uo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 1

KEEP=0
for arg in "$@"; do
    case "$arg" in
        --keep) KEEP=1 ;;
        -h|--help) sed -n '2,14p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done

PORT="${SMOKE_WEB_PORT:-8792}"
CDP_PORT="${SMOKE_CDP_PORT:-9333}"
WAIT="${SMOKE_WEB_WAIT:-20}"
OUT_DIR="$PWD/target/verify"
PNG="$OUT_DIR/smoke-web.png"
LOG="$OUT_DIR/smoke-web.log"
DEMO="$PWD/examples/dcc-demo"
mkdir -p "$OUT_DIR"
rm -f "$PNG" "$LOG"

CHROME=""
for candidate in \
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
    "/Applications/Chromium.app/Contents/MacOS/Chromium" \
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge" \
    "$(command -v google-chrome || true)" \
    "$(command -v chromium || true)"; do
    if [ -n "$candidate" ] && [ -x "$candidate" ]; then CHROME="$candidate"; break; fi
done
if [ -z "$CHROME" ]; then
    echo "smoke-web: no Chrome, Chromium or Edge found" >&2
    exit 1
fi
if ! command -v python3 >/dev/null 2>&1; then
    echo "smoke-web: python3 is required" >&2
    exit 1
fi

NSH="$(command -v nsh || true)"
[ -n "$NSH" ] || NSH="$PWD/vendor/nsh/target/debug/nsh"
if [ ! -x "$NSH" ]; then
    echo "smoke-web: no nsh CLI (build vendor/nsh or put nsh on PATH)" >&2
    exit 1
fi

if [ -d /opt/homebrew/opt/llvm/bin ]; then
    export PATH="/opt/homebrew/opt/llvm/bin:$PATH"
fi

cleanup() {
    [ "$KEEP" = 1 ] && return
    [ -n "${DEV_PID:-}" ] && kill "$DEV_PID" 2>/dev/null
    [ -n "${CHROME_PID:-}" ] && kill "$CHROME_PID" 2>/dev/null
    pkill -f "nsh run --target web --port $PORT" 2>/dev/null
    pkill -f "user-data-dir=$OUT_DIR/chrome-smoke" 2>/dev/null
}
trap cleanup EXIT

echo "smoke-web: starting the web dev server on port $PORT"
"$NSH" run --target web --port "$PORT" "$DEMO" >>"$LOG" 2>&1 &
DEV_PID=$!

deadline=$((SECONDS + 600))
# The session prints the page's address once the runtime is built and the
# server listens; keep polling until then.
until grep -q 'open in a browser: http://127.0.0.1:' "$LOG" 2>/dev/null; do
    if ! kill -0 "$DEV_PID" 2>/dev/null; then
        echo "smoke-web: the web dev server exited" >&2
        tail -20 "$LOG" >&2
        exit 1
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
        echo "smoke-web: the web dev server did not start" >&2
        tail -20 "$LOG" >&2
        exit 1
    fi
    sleep 1
done

echo "smoke-web: launching the browser"
"$CHROME" --headless=new --remote-debugging-port="$CDP_PORT" \
    --user-data-dir="$OUT_DIR/chrome-smoke" --no-first-run --no-default-browser-check \
    --enable-unsafe-webgpu --use-angle=metal --window-size=1400,900 \
    "http://127.0.0.1:$PORT/" >>"$LOG" 2>&1 &
CHROME_PID=$!

python3 "$PWD/scripts/smoke-web-cdp.py" "$CDP_PORT" "$PNG" "$WAIT"
