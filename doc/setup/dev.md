---
title: Development
description: Build, test, and debug the MoQ repository
---

# Development

The repository uses [Just](https://github.com/casey/just) inside a [Nix](https://nixos.org/download.html) dev shell (`nix develop`) so local tools match CI. Set `ALLOW_HOST_TOOLCHAIN=1` only if running outside Nix.

Narrow shells are available for faster entry: `.#rs` (Rust) and `.#js` (TypeScript/browser) can run `just check` and `just fix` for their selected tools; `.#ffi` (bindings), `.#drafts`, `.#infra`, and `.#android` / `.#android-test` (Linux x86\_64) run their direct module recipes (e.g. `just go check`, `just drafts check`, `just rs android`). Use the default shell for `just ci`.

| Command | Purpose |
| --- | --- |
| `just` | Start local relay, test publisher, and web demo (`http://localhost:5173/watch.html`). |
| `just --list` | List all recipes (e.g. `just --list test`). |
| `just fix` | Auto-format, lint, and update JS API reports for changed packages. |
| `just check` | Lint, compile, and test changed packages and their dependents (`--all` for everything). |
| `just ci` | Run the merge queue's strict Linux gate locally before pushing. |
| `just gate [module]` | Run `just ci --all` (optionally scoped to one module like `rs`). |
| `just rs fast <crate> [filter]` | Run one Rust crate's package-scoped nextest loop. |
| `just js fast <package> [filter]` | Run one JS package's tests, TypeScript check, and changed-file Biome check. |
| `just pub bbb [url]` | Publish Big Buck Bunny (`tos [url]`, `clock <publish\|subscribe> [url]`, `gst <name> [url]`, and `hls <name> [url]` also available). |
| `just relay` | Run a standalone local relay. |

See [Repository map](/setup/repository) to locate crates, packages, and tests, and [Examples](/setup/examples) for runnable consumers.

## Checks and tests

`just check` automatically scopes to packages affected by your branch diff (pass `CHECK_RERUN=1` to bypass passes cached on this host or shared between hosts).

| What you changed | Run |
| --- | --- |
| General code | `just check` (`just rs fast <crate>`, `just js fast <package>`, or `just --list rs`/`just --list js` for targeted checks and proofs) |
| Wire protocol, FFI, or gateways | `just test interop --changed origin/main` (Nightly runs the full client matrix) |
| Browser capture/playback | `just test media` and the [web demo](/bin/demo) |
| Benchmarks | [`bench/README.md`](https://github.com/moq-dev/moq/blob/main/bench/README.md) |

See [`test/README.md`](https://github.com/moq-dev/moq/blob/main/test/README.md) for all test suites and failure log locations.

## Editing documentation

Keep guides concise and link to rustdoc, TSDoc, `--help`, and `drafts/` for full references. Register new pages in `doc/.vitepress/config.ts`.

```bash
bun run --cwd doc dev       # live preview
bun run --cwd doc check     # type-check VitePress/site TypeScript
bun run --cwd doc test      # run site unit tests
bun run --cwd doc build     # build site (including TypeDoc, drafts, dead-link & fragment checks)
```

`just check` also lints Markdown with `rumdl` and type-checks Rust and TypeScript code fences via `doc/lib/snippets/check.py`. Protocol specs live in `drafts/`; `doc/draft/` and `doc/lib/js/api/` are generated automatically during build.

## Debugging

```bash
RUST_LOG=debug just            # verbose logs
RUST_LOG=moq_net=trace just    # single crate
RUST_LOG=info,kuic::=debug,moq_tokio::quic::driver=debug just  # QUIC, capped at info unless named like this
RUST_BACKTRACE=1 just          # panic backtraces
```

Use [Inspect a relay](/bin/inspect) (`moq announced`, `moq fetch`, or `curl`) to see what a running relay holds.

## Windows

- On **WSL**, use the Nix dev shell as on Linux (clone with LF line endings; disable `core.autocrlf`).
- On **native Windows**, run `.\sh\setup.bat` from an Administrator terminal to install Git, GitHub CLI, Rust, Bun, Node, uv, Just, CMake, FFmpeg, and VS Build Tools via `winget`, then run `just` recipes from **Git Bash** (not PowerShell or `cmd`).

## Before opening a pull request

Have your coding agent run [`/quest-start` or `/quest-run`](https://github.com/moq-dev/moq/blob/main/CONTRIBUTING.md#ai) to take a planned task all the way to a PR.

```bash
just fix
just ci
```

See [`CONTRIBUTING.md`](https://github.com/moq-dev/moq/blob/main/CONTRIBUTING.md) and [Agent setup](/setup/agent).
