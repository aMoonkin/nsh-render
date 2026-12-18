# Contributing to `nsh-render`

Thank you for your interest in contributing to `nsh-render`!

## Prerequisites

- **Rust toolchain**: `stable` via [`rust-toolchain.toml`](rust-toolchain.toml) (MSRV `1.98`, edition 2024).
- **Submodule**: clone with `--recursive` (or run `git submodule update --init --recursive`) to populate `vendor/nsh`.
- **Node.js**: required when running `nsh check` / `nsh package` or the web smoke script.
- **macOS wasm32 builds**: building the web runtime on macOS requires LLVM `clang`/`llvm-ar` (e.g. Homebrew `llvm`).
- **Linux builds/tests**: GTK 4.14+ and graphics development packages (`libgtk-4-dev`, `libpango1.0-dev`, `libcairo2-dev`, `libgdk-pixbuf-2.0-dev`, `libglib2.0-dev`, `libgraphene-1.0-dev`, `libepoxy-dev`, `libvulkan-dev`, `libegl-dev`, `libwayland-dev`, `libx11-dev`, `libxkbcommon-dev`, `libxcb1-dev`) plus `xvfb` / `xauth` for the GTK widget test (run the suite under `xvfb-run -a`).

## Workspace Rules

1. **Keep `vendor/nsh/` read-only.** Changes to upstream Native Shell belong in [`longbridge/nsh`](https://github.com/longbridge/nsh), not in this repository.
2. **Respect crate dependency direction.** `nsh-render-core` stays backend-neutral and free of scene/engine vocabulary; platform crates (`nsh-render-linux`, `nsh-render-macos`, `nsh-render-windows`, `nsh-render-web`) depend only on the bridge contract and their host toolkit (never on a specific renderer backend unless behind an optional feature). `scripts/verify.sh` enforces these boundaries automatically.
3. **Zero-copy native contract.** Native production builds on Apple and Windows must never enable `readback-frames` or silently fall back to CPU readback for GPU sources. Linux's portable GTK presenter reports its readback path explicitly as `Readback` / `Upload`; its `Frame::DmaBuf` path reports `DmaBuf` only when the GTK renderer and display actually import the DMA-BUF.
4. **Code quality.**
   - Avoid `.unwrap()` / `.expect()` in production code paths; handle errors explicitly and use poison-tolerant mutex locks.
   - Document every `unsafe` block with a concise `// SAFETY:` comment stating the exact invariants.
   - Keep `cargo fmt --all` and `cargo clippy --all-targets -- -D warnings` clean.

## Local Verification

Run the verification suite before opening a pull request:

```sh
# Fast local check (format, clippy, workspace tests, docs, architecture guards)
scripts/verify.sh --quick

# Portable-only check (no GPU / platform SDK required, e.g. Linux)
scripts/verify.sh --quick --portable

# Full 22-step verification (adds Windows/wasm cross-checks, facade feature matrix, app packaging)
scripts/verify.sh
```

Platform smoke scripts (require a live desktop/browser session and the `nsh` CLI):

```sh
scripts/smoke-macos.sh
scripts/smoke-web.sh
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\smoke-windows.ps1
```

## Pull Requests

- Keep PRs focused on a single concern and include tests for behavioral changes.
- Update relevant documentation (`docs/`, `README.md`, `README.zh-CN.md`) when changing contracts, protocols, or platform behavior.
- Note what platforms and verification steps you ran in the PR description.

## License

By contributing to `nsh-render`, you agree that your contributions will be licensed under the [Apache License 2.0](LICENSE).
