#!/usr/bin/env bash
# Type-check and bundle the example apps with the NSH CLI.
#
# The examples are NSH applications, not only Rust crates. `cargo check` sees
# none of what makes them applications: the `#[native_module]` registration an
# app crate must have, the TSX entry, the imports it resolves and the bytecode
# the bundler produces. An app without the module builds as a crate and fails
# at run time, which is how `examples/minimal-source` shipped broken once.
#
# The CLI comes from `$NSH`, then `nsh` on `PATH`, then the vendored build at
# `vendor/nsh/target/debug/nsh`. With none of them the check is skipped: the
# vendored CLI is a whole Rust build, and this script checks, it does not
# build. Exit 0 when every app passes or the CLI is absent, 1 when an app fails.
#
#   scripts/check-apps.sh            # check and bundle every example
#   scripts/check-apps.sh --check    # type-check only

set -uo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 1

BUILD=1
if [ "${1:-}" = "--check" ]; then
    BUILD=0
fi

if [ -n "${NSH:-}" ] && [ -x "${NSH}" ]; then
    nsh="$NSH"
elif command -v nsh >/dev/null 2>&1; then
    nsh="$(command -v nsh)"
elif [ -x vendor/nsh/target/debug/nsh ]; then
    nsh="vendor/nsh/target/debug/nsh"
else
    echo "skipped: no nsh CLI (set \$NSH, install nsh, or build the vendored one)"
    exit 0
fi

echo "using $nsh"
status=0
for app in examples/dcc-demo examples/minimal-source examples/vello-source examples/vulkan-source; do
    if "$nsh" check "$app"; then
        echo "checked $app"
    else
        echo "FAILED: $app does not type-check"
        status=1
        continue
    fi
    if [ "$BUILD" = 1 ]; then
        if "$nsh" build "$app"; then
            echo "built $app"
        else
            echo "FAILED: $app does not bundle"
            status=1
        fi
    fi
done
exit "$status"
