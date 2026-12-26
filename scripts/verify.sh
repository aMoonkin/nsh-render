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
#   scripts/verify.sh --portable # tests of the crates that need no GPU
#   scripts/verify.sh --list     # print the steps without running them
#
# The wasm build needs an `llvm-ar` for cc-rs; the Homebrew LLVM provides
# it (`/opt/homebrew/opt/llvm/bin` on the development Mac).

set -uo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 1

QUICK=0
LIST_ONLY=0
PORTABLE=0
for arg in "$@"; do
    case "$arg" in
        --quick) QUICK=1 ;;
        --portable) PORTABLE=1 ;;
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

# Print why a step failed. Cargo emits manifest warnings (`unused_dependencies`
# on Cargo 1.100) after the compile diagnostics, so the tail alone can bury a
# rustc error entirely. When the log has `error:`/`error[CODE]:` lines, print
# each error with the lines that locate and explain it first, then the tail.
print_failure_excerpt() {
    local log="$1" plain esc
    esc=$(printf '\033')
    plain=$(sed "s/${esc}\\[[0-9;]*m//g" "$log")
    if printf '%s\n' "$plain" | grep -qE '^error(\[|:)'; then
        printf '    | errors:\n'
        printf '%s\n' "$plain" | awk '
            { line[NR] = $0 }
            END {
                # Keep each error and the location, snippet and notes that
                # follow it; overlapping windows print a line only once.
                for (i = 1; i <= NR; i++) {
                    if (line[i] ~ /^error(\[|:)/) {
                        for (j = i; j <= i + 12 && j <= NR; j++) {
                            keep[j] = 1
                        }
                    }
                }
                for (i = 1; i <= NR; i++) {
                    if (keep[i]) {
                        print "    | " line[i]
                    }
                }
            }
        '
        printf '    | --- last 40 lines ---\n'
    fi
    printf '%s\n' "$plain" | tail -n 40 | sed 's/^/    | /'
}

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
        print_failure_excerpt "$log"
        FAILED+=("$name")
    fi
}

# Whether the workspace has a package by this name (an optional crate).
has_package() {
    cargo metadata --no-deps --format-version 1 2>/dev/null \
        | grep -q "\"name\":\"$1\""
}

# The direct dependencies of a package on every target, for the
# dependency-direction step: target-gated edges count too.
deps_of() {
    cargo tree -p "$1" --depth 1 --edges normal --prefix none --target all 2>/dev/null \
        | sed '1d' | awk '{print $1}' | sort -u
}

# The platform crates and the component rules know the bridge contract
# only: the facade is what pairs them with a renderer. They must not depend
# on the hosting contract, the scene vocabulary or any backend (I3).
check_platform_contract_only() {
    local package dep violations=0
    for package in nsh-render-component nsh-render-linux nsh-render-macos \
        nsh-render-apple nsh-render-ios nsh-render-windows; do
        for dep in nsh-render-runtime nsh-render-scene nsh-render-wgpu nsh-render-cpu; do
            if printf '%s\n' "$(deps_of "$package")" | grep -qx "$dep"; then
                echo "$package depends on $dep"
                violations=1
            fi
        done
    done
    if [ "$violations" = 1 ]; then
        return 1
    fi
}

# I6: the bridge contract's sources never name the scene vocabulary.
# Comments and doc comments are stripped first, so prose may say "scene
# layer" without tripping the guard; string contents are blanked too.
check_bridge_vocabulary_free() {
    python3 - <<'PY'
import pathlib
import re
import sys

IDENTIFIERS = re.compile(r"\b(Scene|DrawId|Mesh|Material|Shading|PickResult)\b")


def strip_comments_and_strings(text):
    out = []
    i, n = 0, len(text)
    while i < n:
        two = text[i : i + 2]
        if two == "//":
            newline = text.find("\n", i)
            i = n if newline == -1 else newline
        elif two == "/*":
            end = text.find("*/", i + 2)
            i = n if end == -1 else end + 2
        elif text[i] == '"':
            # Keep the quotes, blank the contents: a string is never an
            # identifier, but it may contain "//".
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            out.append('""')
            i = j + 1
        else:
            out.append(text[i])
            i += 1
    return "".join(out)


violations = []
for path in sorted(pathlib.Path("crates/nsh-render-core/src").rglob("*.rs")):
    for lineno, line in enumerate(strip_comments_and_strings(path.read_text()).splitlines(), 1):
        match = IDENTIFIERS.search(line)
        if match:
            violations.append(f"{path}:{lineno}: {match.group(1)}")
if violations:
    print("the bridge contract names the scene vocabulary:", file=sys.stderr)
    print("\n".join(violations), file=sys.stderr)
    sys.exit(1)
print("the bridge contract never names the scene vocabulary")
PY
}

# I7: the renderer is removable — a facade built with no default features
# has no runtime, scene or backend crate in its dependency graph.
check_renderer_removable() {
    local tree crate violations=0
    tree=$(cargo tree -p nsh-render --no-default-features --prefix none 2>/dev/null \
        | awk '{print $1}' | sort -u)
    for crate in nsh-render-runtime nsh-render-scene nsh-render-scene-wgpu \
        nsh-render-wgpu nsh-render-cpu wgpu; do
        if printf '%s\n' "$tree" | grep -qx "$crate"; then
            echo "the no-features facade graph contains $crate"
            violations=1
        fi
    done
    if [ "$violations" = 1 ]; then
        return 1
    fi
    echo "the no-features facade graph has no renderer crate"
}

# The zero-copy contract: no application build may carry the test-only
# `readback-frames` feature, so a native app has no CPU-readback frame to
# name.
check_no_readback_frames() {
    local app
    for app in nsh-dcc-demo-native nsh-minimal-source-native \
        nsh-vello-source-native nsh-vulkan-source-native; do
        if cargo tree -p "$app" -e features 2>/dev/null | grep -q readback-frames; then
            echo "$app carries the readback-frames feature"
            return 1
        fi
    done
    echo "no application build carries readback-frames"
}

check_dependency_direction() {
    local violations=0
    # The contract crate depends only on serde_json.
    for dep in $(deps_of nsh-render-core); do
        if [ "$dep" != serde_json ]; then
            echo "nsh-render-core depends on $dep"
            violations=1
        fi
    done
    # The hosting contract and the starter vocabulary each depend on the
    # bridge contract alone, and never on each other (I2).
    local contract
    for contract in nsh-render-runtime nsh-render-scene; do
        if ! has_package "$contract"; then
            continue
        fi
        for dep in $(deps_of "$contract"); do
            if [ "$dep" != nsh-render-core ]; then
                echo "$contract depends on $dep"
                violations=1
            fi
        done
    done
    # The backends, the component rules and every platform crate build on
    # the contract and never on the facade.
    local package deps
    for package in nsh-render-scene-wgpu nsh-render-wgpu nsh-render-cpu \
        nsh-render-component nsh-render-linux nsh-render-macos nsh-render-apple \
        nsh-render-ios nsh-render-windows nsh-render-web; do
        deps=$(deps_of "$package")
        if ! printf '%s\n' "$deps" | grep -qx nsh-render-core; then
            echo "$package does not depend on nsh-render-core"
            violations=1
        fi
        if printf '%s\n' "$deps" | grep -qx nsh-render; then
            echo "$package depends on the facade nsh-render"
            violations=1
        fi
    done
    # The software backend is independent of the wgpu backend.
    if printf '%s\n' "$(deps_of nsh-render-cpu)" | grep -qx nsh-render-wgpu; then
        echo "nsh-render-cpu depends on nsh-render-wgpu"
        violations=1
    fi
    # The web presenter is contract-only: built without its `renderer`
    # feature, the web crate carries no renderer crate — the web host
    # compiles without the built-in renderer, the same seam the native
    # platforms compile through. The component host rules are not a
    # renderer: the web component registry reuses them.
    local web_dep
    for web_dep in $(cargo tree -p nsh-render-web --no-default-features \
        --depth 1 --edges normal --prefix none --target wasm32-unknown-unknown 2>/dev/null \
        | sed '1d' | awk '{print $1}' | sort -u); do
        case "$web_dep" in
            nsh-render-core|nsh-render-component|nsh-core|png|wasm-bindgen|web-sys) ;;
            *)
                echo "the web presenter depends on $web_dep"
                violations=1
                ;;
        esac
    done
    # The neutral renderer is portable and host-free: it depends on the
    # contract and wgpu only, never on the wgpu backend or a platform crate.
    for dep in $(deps_of nsh-render-scene-wgpu); do
        case "$dep" in
            nsh-render-core|nsh-render-scene|wgpu) ;;
            *)
                echo "nsh-render-scene-wgpu depends on $dep"
                violations=1
                ;;
        esac
    done
    if ! check_platform_contract_only; then
        violations=1
    fi
    # The shared Apple core is independent of AppKit/UIKit, the platform
    # registries, the component host rules and the two presenters that sit
    # above it.
    for dep in $(deps_of nsh-render-apple); do
        case "$dep" in
            objc2-app-kit|objc2-ui-kit|nsh-platform-*|nsh-core|nsh-base|nsh-render-component|nsh-render-macos|nsh-render-ios)
                echo "nsh-render-apple depends on $dep"
                violations=1
                ;;
        esac
    done
    # The component host rules must not reach into the engine or a platform.
    if has_package nsh-render-component; then
        for dep in $(deps_of nsh-render-component); do
            case "$dep" in
                nsh-platform-*|nsh-core|nsh-base|objc2-*|windows|gtk4|gdk4|glib|gio)
                    echo "nsh-render-component depends on $dep"
                    violations=1
                    ;;
            esac
        done
    fi
    # Only the facade pairs a backend with a platform: it depends on the
    # contract, the backend, the component rules and every platform crate.
    local facade_deps
    facade_deps=$(deps_of nsh-render)
    for dep in nsh-render-core nsh-render-runtime nsh-render-scene nsh-render-wgpu \
        nsh-render-component nsh-render-linux nsh-render-macos nsh-render-ios \
        nsh-render-windows nsh-render-web; do
        if ! printf '%s\n' "$facade_deps" | grep -qx "$dep"; then
            echo "nsh-render does not depend on $dep"
            violations=1
        fi
    done
    if [ "$violations" = 1 ]; then
        return 1
    fi
    echo "dependency direction holds"
}

# Whether the iOS cross-target checks can run here: macOS with an Xcode iOS
# SDK and both Rust targets installed. Prints why and returns non-zero (which
# each check turns into a skip) otherwise.
ios_ready() {
    if [ "$(uname -s)" != "Darwin" ]; then
        echo "skipped: iOS checks need macOS"
        return 1
    fi
    if ! xcrun --sdk iphonesimulator --show-sdk-path >/dev/null 2>&1 \
        && [ -z "${DEVELOPER_DIR:-}" ] \
        && [ -d /Applications/Xcode.app/Contents/Developer ]; then
        export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
    fi
    if ! xcrun --sdk iphonesimulator --show-sdk-path >/dev/null 2>&1 \
        || ! xcrun --sdk iphoneos --show-sdk-path >/dev/null 2>&1; then
        echo "skipped: no Xcode iOS SDK"
        return 1
    fi
    local target
    for target in aarch64-apple-ios-sim aarch64-apple-ios; do
        if ! rustup target list --installed 2>/dev/null | grep -qx "$target"; then
            echo "skipped: the $target target is not installed"
            return 1
        fi
    done
}

check_ios_sim_clippy() {
    ios_ready || return 0
    env CARGO_TARGET_DIR=target/iostgt cargo clippy \
        -p nsh-render -p nsh-render-apple -p nsh-render-ios -p nsh-render-wgpu \
        -p nsh-dcc-demo-native -p nsh-minimal-source-native \
        -p nsh-vello-source-native \
        --target aarch64-apple-ios-sim -- -D warnings
}

check_ios_sim_tests_clippy() {
    ios_ready || return 0
    env CARGO_TARGET_DIR=target/iostgt cargo clippy \
        -p nsh-render-apple -p nsh-render-ios \
        -p nsh-vello-source-native -p nsh-dcc-demo-native --tests \
        --target aarch64-apple-ios-sim -- -D warnings
}

check_ios_sim_readback() {
    ios_ready || return 0
    env CARGO_TARGET_DIR=target/iostgt cargo check \
        -p nsh-render-ios --features readback-frames \
        --target aarch64-apple-ios-sim
}

check_ios_sim_docs() {
    ios_ready || return 0
    env RUSTDOCFLAGS="-D warnings" CARGO_TARGET_DIR=target/iostgt cargo doc \
        -p nsh-render -p nsh-render-apple -p nsh-render-ios --no-deps \
        --target aarch64-apple-ios-sim
}

check_ios_device_clippy() {
    ios_ready || return 0
    env CARGO_TARGET_DIR=target/iostgt cargo clippy \
        -p nsh-render -p nsh-render-ios -p nsh-dcc-demo-native \
        --target aarch64-apple-ios -- -D warnings
}

# Format the workspace members only. `--all` also walks local path
# dependencies, which includes the read-only `vendor/nsh` submodule; its
# committed files are not ours to reformat.
step "format" cargo fmt -p nsh-render -p nsh-render-core -p nsh-render-cpu \
    -p nsh-render-runtime -p nsh-render-scene -p nsh-render-scene-wgpu \
    -p nsh-render-wgpu -p nsh-render-component -p nsh-render-linux \
    -p nsh-render-macos -p nsh-render-apple -p nsh-render-ios \
    -p nsh-render-windows -p nsh-render-web \
    -p nsh-dcc-demo-native -p nsh-minimal-source-native \
    -p nsh-vello-source-native -p nsh-vulkan-source-native -- --check
step "clippy" cargo clippy --workspace --all-targets -- -D warnings
if [ "$PORTABLE" = 1 ]; then
    # A hosted runner has no Metal or DX12 device, so the crates that
    # create one keep their tests on a developer machine.
    step "tests (portable)" cargo test -p nsh-render-core \
        -p nsh-render-runtime -p nsh-render-scene -p nsh-render-cpu \
        -p nsh-render-component -p nsh-render-linux -p nsh-render-ios \
        -p nsh-minimal-source-native \
        -p nsh-vello-source-native -p nsh-vulkan-source-native
    # The demo's worker tests need a GPU adapter (Metal on macOS, Vulkan on
    # Linux) that hosted runners do not provide; skip them here.
    step "tests (portable, demo)" cargo test -p nsh-dcc-demo-native -- --skip worker::
else
    step "tests" cargo test --workspace
fi
step "docs" env "RUSTDOCFLAGS=-D warnings" cargo doc --workspace --no-deps
# A crate that compiles empty on the hosted runners hides its module docs
# from the step above: rustdoc still resolves the links in a crate-level
# `//!` comment, so a link to an item that only exists on macOS breaks the
# Linux job alone. Building the example crates for a target where they are
# empty catches that here. CI runners do not install that target, and the
# Linux job's own doc step is the real check there, so this step skips when
# the target is missing.
check_empty_target_docs() {
    if ! rustup target list --installed 2>/dev/null | grep -qx wasm32-unknown-unknown; then
        echo "skipped: the wasm32-unknown-unknown target is not installed"
        return 0
    fi
    RUSTDOCFLAGS="-D warnings" cargo doc -p nsh-render-apple -p nsh-render-ios \
        -p nsh-dcc-demo-native -p nsh-minimal-source-native \
        -p nsh-vello-source-native -p nsh-vulkan-source-native \
        --no-deps --target wasm32-unknown-unknown
}

step "docs (empty targets)" check_empty_target_docs
step "demo host check" cargo check -p nsh-dcc-demo-native
step "app check" scripts/check-apps.sh
step "facade no features" cargo check -p nsh-render --no-default-features
step "facade wgpu only" cargo check -p nsh-render --no-default-features --features wgpu
step "facade renderer only" \
    cargo check -p nsh-render --no-default-features --features renderer
step "facade component only" \
    cargo check -p nsh-render --no-default-features --features component
step "facade default" cargo check -p nsh-render

if [ "$QUICK" = 0 ]; then
    step "windows target check" \
        env CARGO_TARGET_DIR=target/wintgt \
        cargo check -p nsh-render -p nsh-render-windows -p nsh-render-component \
        -p nsh-render-cpu -p nsh-render-scene-wgpu --target x86_64-pc-windows-msvc
    # Cross-compiling the tests catches test-only errors for the Windows
    # destruction-order and host suites, which run on a Windows machine.
    step "windows test check" \
        env CARGO_TARGET_DIR=target/wintgt \
        cargo check -p nsh-render-wgpu -p nsh-render-component -p nsh-render-windows \
        -p nsh-render-cpu --tests --target x86_64-pc-windows-msvc
    step "wasm target check" \
        env CARGO_TARGET_DIR=target/wasmtgt \
        cargo check -p nsh-render -p nsh-render-web -p nsh-render-cpu \
        -p nsh-render-scene-wgpu --target wasm32-unknown-unknown
    step "demo wasm check" \
        env CARGO_TARGET_DIR=target/wasmtgt \
        cargo check -p nsh-dcc-demo-native --target wasm32-unknown-unknown
    # The web host without its built-in renderer: the presenter alone must
    # compile for wasm32, the same seam the native platforms compile through.
    step "web host standalone" \
        env CARGO_TARGET_DIR=target/wasmtgt \
        cargo check -p nsh-render-web --no-default-features --target wasm32-unknown-unknown
    # The iOS cross-checks run when Xcode's iOS SDK and both Rust targets are
    # available; elsewhere they skip cleanly. They cover the presenter on the
    # simulator (clippy, tests clippy and the test-only readback feature), the
    # docs, and the physical-device target clippy.
    step "ios sim clippy" check_ios_sim_clippy
    step "ios sim tests clippy" check_ios_sim_tests_clippy
    step "ios sim readback check" check_ios_sim_readback
    step "ios sim docs" check_ios_sim_docs
    step "ios device clippy" check_ios_device_clippy
fi

step "platform contract only" check_platform_contract_only
step "dependency direction" check_dependency_direction
step "bridge vocabulary free" check_bridge_vocabulary_free
step "renderer removable" check_renderer_removable
step "no readback frames in apps" check_no_readback_frames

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
