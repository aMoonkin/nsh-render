#!/usr/bin/env bash
# Local verification for the nsh-render workspace.
#
# Runs the same checks on every stage of the refactor: formatting, lints,
# workspace tests, documentation, the cross-target builds (Windows, wasm and
# the demo's two hosts) and the dependency direction the crate graph promises.
# Every step logs to target/verify/; the script exits non-zero when any step
# failed, so it can gate a commit or a hand-off.
#
# Usage:
#   scripts/verify.sh            # everything (about a couple of minutes warm)
#   scripts/verify.sh --quick    # host-only: fmt, clippy, tests, docs
#   scripts/verify.sh --list     # print the steps without running them
#
# The wasm build needs an `llvm-ar` for cc-rs; the Homebrew LLVM provides
# it (`/opt/homebrew/opt/llvm/bin` on the development Mac).

set -uo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 1

QUICK=0
LIST_ONLY=0
for arg in "$@"; do
    case "$arg" in
        --quick) QUICK=1 ;;
        --list) LIST_ONLY=1 ;;
        -h|--help)
            sed -n '2,20p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "unknown argument: $arg" >&2
            exit 2
            ;;
    esac
done

LOG_DIR="${VERIFY_LOG_DIR:-target/verify}"
mkdir -p "$LOG_DIR"

export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"
# cc-rs wants llvm-ar for the wasm target; harmless elsewhere.
if [ -d /opt/homebrew/opt/llvm/bin ]; then
    export PATH="/opt/homebrew/opt/llvm/bin:$PATH"
fi

FAILED=()
PASSED=0
TOTAL=0

step() {
    local name="$1"
    shift
    TOTAL=$((TOTAL + 1))
    if [ "$LIST_ONLY" = 1 ]; then
        echo "  - $name"
        return
    fi
    local log="$LOG_DIR/${name// /_}.log"
    local start=$SECONDS
    printf '==> %s\n' "$name"
    if "$@" >"$log" 2>&1; then
        printf '    ok (%ss)\n' "$((SECONDS - start))"
        PASSED=$((PASSED + 1))
    else
        printf '    FAILED (%ss); log: %s\n' "$((SECONDS - start))" "$log"
        tail -n 40 "$log" | sed 's/^/    | /'
        FAILED+=("$name")
    fi
}

# Whether the workspace has a package by this name (an optional crate).
has_package() {
    cargo metadata --no-deps --format-version 1 2>/dev/null \
        | grep -q "\"name\":\"$1\""
}

# The direct dependencies of a package, for the dependency-direction step.
deps_of() {
    cargo tree -p "$1" --depth 1 --edges normal --prefix none 2>/dev/null \
        | sed '1d' | awk '{print $1}' | sort -u
}

check_dependency_direction() {
    local violations=0
    # The contract crate must stay backend- and platform-neutral.
    for dep in $(deps_of nsh-render-core); do
        case "$dep" in
            wgpu|nsh-platform-*|nsh-core|nsh-base|objc2-*|windows)
                echo "nsh-render-core depends on $dep"
                violations=1
                ;;
        esac
    done
    # The component host rules must not reach into the engine or a platform.
    if has_package nsh-render-component; then
        for dep in $(deps_of nsh-render-component); do
            case "$dep" in
                nsh-platform-*|nsh-core|nsh-base|objc2-*|windows)
                    echo "nsh-render-component depends on $dep"
                    violations=1
                    ;;
            esac
        done
    fi
    if [ "$violations" = 1 ]; then
        return 1
    fi
    echo "dependency direction holds"
}

step "format" cargo fmt --all -- --check
step "clippy" cargo clippy --workspace --all-targets -- -D warnings
step "tests" cargo test --workspace
step "docs" env "RUSTDOCFLAGS=-D warnings" cargo doc --workspace --no-deps
step "demo host check" cargo check -p nsh-dcc-demo-native

if [ "$QUICK" = 0 ]; then
    step "windows target check" \
        env CARGO_TARGET_DIR=target/wintgt \
        cargo check -p nsh-render-windows --target x86_64-pc-windows-msvc
    # Cross-compiling the tests catches test-only errors for the Windows
    # destruction-order and host suites, which run on a Windows machine.
    step "windows test check" \
        env CARGO_TARGET_DIR=target/wintgt \
        cargo check -p nsh-render-wgpu -p nsh-render-component -p nsh-render-windows \
        --tests --target x86_64-pc-windows-msvc
    step "wasm target check" \
        env CARGO_TARGET_DIR=target/wasmtgt \
        cargo check -p nsh-render-web --target wasm32-unknown-unknown
    step "demo wasm check" \
        env CARGO_TARGET_DIR=target/wasmtgt \
        cargo check -p nsh-dcc-demo-native --target wasm32-unknown-unknown
fi

step "dependency direction" check_dependency_direction

if [ "$LIST_ONLY" = 1 ]; then
    exit 0
fi

echo
if [ "${#FAILED[@]}" -eq 0 ]; then
    echo "verify: $PASSED/$TOTAL steps passed"
    exit 0
fi
echo "verify: ${#FAILED[@]}/$TOTAL steps failed:"
for name in "${FAILED[@]}"; do
    echo "  - $name (log: $LOG_DIR/${name// /_}.log)"
done
exit 1
