#!/usr/bin/env bash
# One real Linux run of an example with a window capture.
#
# Starts the example's dev server, launches its Linux development host with
# `NSH_RENDER_CAPTURE` set, waits for the PNG, then stops the host and the
# dev server. When neither DISPLAY nor WAYLAND_DISPLAY is set, the host runs
# under `xvfb-run -a`.
#
# Usage:
#   scripts/smoke-linux.sh [demo]     # default dcc-demo, or $SMOKE_DEMO
#
# Valid demos: dcc-demo, minimal-source, vello-source, vulkan-source.
#
# Exits:
#   0  captured a non-empty valid PNG
#   1  the run failed (no PNG, the host died, the dev server failed)
#   2  skipped: the nsh CLI is unavailable, or there is no display and no
#      xvfb-run
#
# Environment overrides: SMOKE_DEMO, SMOKE_PORT (8899),
# SMOKE_CAPTURE_AFTER (30), SMOKE_HOST_TIMEOUT (90s), SMOKE_DEV_TIMEOUT
# (600s), SMOKE_ALLOW_SOFTWARE=1. With dcc-demo and SMOKE_ALLOW_SOFTWARE
# unset, software adapters are allowed automatically when the machine has no
# /dev/dri/renderD* GPU node.
#
# This is a smoke script, not part of scripts/verify.sh: it needs the
# example's dev server, a display (or Xvfb) and a few seconds of a real
# window.

set -uo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 1

PORT="${SMOKE_PORT:-8899}"
AFTER="${SMOKE_CAPTURE_AFTER:-30}"
HOST_TIMEOUT="${SMOKE_HOST_TIMEOUT:-90}"
DEV_TIMEOUT="${SMOKE_DEV_TIMEOUT:-600}"
OUT_DIR="$PWD/target/verify"
PNG="$OUT_DIR/smoke-linux.png"
LOG="$OUT_DIR/smoke-linux.log"

DEMO_NAME="${1:-${SMOKE_DEMO:-dcc-demo}}"
case "$DEMO_NAME" in
    dcc-demo)
        PACKAGE="nsh-dcc-demo-native"
        ;;
    minimal-source)
        PACKAGE="nsh-minimal-source-native"
        ;;
    vello-source)
        PACKAGE="nsh-vello-source-native"
        ;;
    vulkan-source)
        PACKAGE="nsh-vulkan-source-native"
        ;;
    *)
        echo "smoke-linux: unknown demo '$DEMO_NAME' (expected dcc-demo, minimal-source, vello-source or vulkan-source)" >&2
        exit 1
        ;;
esac
DEMO="$PWD/examples/$DEMO_NAME"
# The generated dev-host crate is `nsh-app-<package>-linux-host` in the app's
# `target/debug` (RustApp::host + bin_name in vendor/nsh's rust_app.rs).
HOST="$DEMO/target/debug/nsh-app-$PACKAGE-linux-host"

skip() {
    echo "smoke-linux: SKIP: $*"
    exit 2
}

if [ -n "${NSH:-}" ] && [ -x "${NSH}" ]; then
    :
elif command -v nsh >/dev/null 2>&1; then
    NSH="$(command -v nsh)"
elif [ -x "$PWD/vendor/nsh/target/debug/nsh" ]; then
    NSH="$PWD/vendor/nsh/target/debug/nsh"
else
    skip "no nsh CLI (set \$NSH, install nsh, or build the vendored one)"
fi

USE_XVFB=0
if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
    if ! command -v xvfb-run >/dev/null 2>&1; then
        skip "no display (DISPLAY/WAYLAND_DISPLAY unset) and xvfb-run is not installed"
    fi
    USE_XVFB=1
fi

mkdir -p "$OUT_DIR"
rm -f "$PNG"
: > "$LOG"

cleanup() {
    # Stop the host process first so `xvfb-run` sees its child exit and tears
    # down its own Xvfb server, then stop the wrapper and the dev server.
    pkill -f "$HOST" 2>/dev/null
    [ -n "${HOST_PID:-}" ] && kill "$HOST_PID" 2>/dev/null
    [ -n "${DEV_PID:-}" ] && kill "$DEV_PID" 2>/dev/null
    [ -n "${BUILD_PID:-}" ] && kill "$BUILD_PID" 2>/dev/null
    pkill -f "nsh dev --server-only --port $PORT" 2>/dev/null
}
trap cleanup EXIT

# `nsh dev --server-only` serves hosts but builds none, so a checkout that
# never ran a host has no binary. `nsh dev` builds it before it launches:
# start it once and stop as soon as the binary appears.
if [ ! -x "$HOST" ]; then
    echo "smoke-linux: building the Linux dev host (first run)"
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
    BUILD_PID=""
    sleep 2
fi

if [ ! -x "$HOST" ]; then
    echo "smoke-linux: the dev host was not built at $HOST" >&2
    tail -20 "$LOG" >&2
    exit 1
fi
# The build host printed its own dev-server URL on another port; clear it
# before the server below so the URL wait reads only this run's line.
: > "$LOG"

echo "smoke-linux: starting the dev server on port $PORT"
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
        echo "smoke-linux: the dev server exited" >&2
        tail -20 "$LOG" >&2
        exit 1
    fi
    sleep 1
done
[ -n "$URL" ] || { echo "smoke-linux: the dev server did not start" >&2; exit 1; }

APP_ID="$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["id"])' "$DEMO/nsh.json")"

export NSH_DEV_APP_DIR="$DEMO"
export NSH_RENDER_CAPTURE="$PNG"
export NSH_RENDER_CAPTURE_AFTER="$AFTER"

# Headless hosts on lavapipe need the explicit software-adapter opt-in. Only
# dcc-demo (the wgpu source) falls back automatically; the other demos can
# opt in with SMOKE_ALLOW_SOFTWARE=1.
if [ "${SMOKE_ALLOW_SOFTWARE:-}" = "1" ]; then
    export NSH_RENDER_ALLOW_SOFTWARE=1
elif [ -z "${SMOKE_ALLOW_SOFTWARE+x}" ] && [ "$DEMO_NAME" = "dcc-demo" ] \
    && ! compgen -G "/dev/dri/renderD*" >/dev/null; then
    export NSH_RENDER_ALLOW_SOFTWARE=1
fi

# The Linux development host accepts `--dev-server`, `--app-id` and
# `--window-size` (see nsh-linux-host); it has no `--name` flag.
if [ "$USE_XVFB" = 1 ]; then
    echo "smoke-linux: launching $DEMO_NAME under xvfb-run via $URL"
    xvfb-run -a "$HOST" --dev-server "$URL" --app-id "$APP_ID" \
        --window-size 900x700 >>"$LOG" 2>&1 &
else
    echo "smoke-linux: launching $DEMO_NAME via $URL"
    "$HOST" --dev-server "$URL" --app-id "$APP_ID" \
        --window-size 900x700 >>"$LOG" 2>&1 &
fi
HOST_PID=$!

PNG_SIGNATURE="89504e470d0a1a0a"
png_signature_matches() {
    [ -s "$PNG" ] || return 1
    local signature
    signature="$(od -An -tx1 -N8 "$PNG" 2>/dev/null | tr -d ' \n')"
    [ "$signature" = "$PNG_SIGNATURE" ]
}

deadline=$((SECONDS + HOST_TIMEOUT))
while [ "$SECONDS" -lt "$deadline" ]; do
    if [ -s "$PNG" ] && png_signature_matches; then
        echo "smoke-linux: captured $(wc -c <"$PNG" | tr -d ' ') bytes to $PNG"
        exit 0
    fi
    if ! kill -0 "$HOST_PID" 2>/dev/null; then
        if [ -s "$PNG" ] && png_signature_matches; then
            echo "smoke-linux: captured $(wc -c <"$PNG" | tr -d ' ') bytes to $PNG"
            exit 0
        fi
        echo "smoke-linux: the host exited before capturing $PNG (log: $LOG)" >&2
        tail -20 "$LOG" >&2
        exit 1
    fi
    sleep 1
done
if [ -s "$PNG" ]; then
    echo "smoke-linux: captured $PNG is not a PNG (bad signature)" >&2
else
    echo "smoke-linux: no capture after ${HOST_TIMEOUT}s (log: $LOG)" >&2
fi
tail -20 "$LOG" >&2
exit 1
