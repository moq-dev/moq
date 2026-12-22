---
title: Development
description: Build, test, and debug the MoQ repository
---

# Development

The repository uses [Just](https://github.com/casey/just) as its command
runner. Run commands inside the Nix dev shell (`nix develop`) so your tools
match CI. `just check` and `just fix` refuse to run outside it; set
`ALLOW_HOST_TOOLCHAIN=1` to use the host toolchain anyway.

Use `nix develop .#rs` for `just rs` commands, `.#js` for TypeScript and
browser-only checks, and `.#ffi` for bindings. The `.#drafts` and `.#infra`
shells cover Internet-Drafts and infrastructure work. On x86_64 Linux,
`nix develop .#android -c just rs android` lints and builds the Android
backends with a pinned NDK, and `nix develop .#android-test` adds the Android
SDK, Gradle 9, and an x86_64 emulator for `just kt android-test` and `just rs
android-test`; both accept the Android SDK license, so they stay opt-in. Use the default shell
for `just check`, `just fix`, packaging, and the cross-language media harness;
`just check` and `just fix` refuse to run in a narrow shell.

| Command | Purpose |
| --- | --- |
| `just` | Start the local relay, test publisher, and web demo. |
| `just --list` | List recipes; use `just --list test` or another module to narrow the list. |
| `just ci-select` | Report whether CI and Rust build setup are needed, without running checks. |
| `just fix` | Format and lint the repository, and regenerate committed JS API reports (`js/*/api/`) for affected packages. |
| `just check` | Lint the repository, and compile and test affected packages. |
| `just ci` | Run the merge queue's gate locally, strictly, before every push. No CI runs on pull requests; for `main` and `release`, only the queue gates landing. |
| `just gate` | `just ci` over every package, as nightly and `release`'s merge queue run it. `just gate rs` runs only the named module. |
| `just fix --all`, `just check --all` | The same, over every package. |
| `just api-diff` | Diff every published API against its last release, the JS reports against ones rendered from `origin/release`. `release`'s merge queue runs it with `--deny`, which fails a backport on any break; while the cycle is additive, `main`'s queue adds `--changed=BASE`, diffing only the surfaces the group's diff can change. |
| `just pub bbb <url>` | Publish Big Buck Bunny (also `tos`, `clock`, `gst`, `hls`). |
| `just relay` | Run a local relay on its own. |
| `just boy` | Run the [MoQ Boy](/bin/demo) demo. |

Recipes default to the local relay at `http://localhost:4443`. Pass
`https://cdn.moq.dev/anon` to use the public relay instead. `just pub bbb`
publishes the original 720p video plus a pre-encoded 360p rendition, so the
player can switch between them without encoding while publishing.

## Find your way around

The [repository map](/setup/repository) links each feature to its implementation
and tests. [Examples](/setup/examples) locates existing consumers to run or
adapt. Commands below run from the repository root.

## Checks and tests

`just check` selects affected packages and their dependents from the branch
diff, including local changes. Repository lints, including Biome over every
supported file, run on every diff. Each language runner prints its selected
packages when it starts. Pass a base explicitly, such as
`just check origin/main`, when needed. Independent modules finish even when
another fails, and any failure keeps the run failing.
[sh/dispatch.sh](https://github.com/moq-dev/moq/blob/main/sh/dispatch.sh)
contains the module selection, with package selection delegated to the
language runners. In the dev shell, outside GitHub Actions, the JS packages, the Go, C, and C++
bindings, and the repository lints over every file run as the tasks
[quest.toml](https://github.com/moq-dev/moq/blob/main/quest.toml) declares,
through `quest test`, which skips a task or JS package whose inputs match a pass
recorded on this host or found in the shared task cache. `CHECK_RERUN=1 just check` runs them anyway.

Repository gates and checks use `quest` on `PATH`. Install [Quest](https://github.com/kixel-ai/quest/blob/main/SETUP.md) before entering the dev shell. Use
`bash sh/quest.sh review --base origin/main` for a local review,
or `bash sh/quest.sh gate COMMAND [ARGS...]` to admit a standalone build.
Outside the dev shell, explicit host toolchains (`ALLOW_HOST_TOOLCHAIN=1`, or Windows without Nix)
report the selected quest executable and version alongside the repository pin;
their build identity is unverified.

| What you changed or need to measure | Start here |
| --- | --- |
| Ordinary source changes | `just check`; [Rust instructions](https://github.com/moq-dev/moq/blob/main/rs/AGENTS.md) and [TypeScript instructions](https://github.com/moq-dev/moq/blob/main/js/AGENTS.md) describe focused test commands and conventions |
| Wire behavior, FFI, or gateways | `just test interop --all`; the [interop guide](https://github.com/moq-dev/moq/blob/main/test/interop/README.md) describes language and version selection |
| Browser capture and playback | The [web demo](/bin/demo) for interactive checks; `just test media` for the browser media harness |
| Transport failure and recovery | [Failure drills](https://github.com/moq-dev/moq/blob/main/test/drill/README.md) |
| Compatibility with published packages | [Wire compatibility](https://github.com/moq-dev/moq/blob/main/test/interop/README.md) and [registry smoke tests](https://github.com/moq-dev/moq/blob/main/test/smoke/README.md) |
| Throughput, latency, fan-out, or memory costs | [Benchmark guide](https://github.com/moq-dev/moq/blob/main/bench/README.md) |

The [test index](https://github.com/moq-dev/moq/blob/main/test/README.md) covers
other harnesses and where failed runs keep logs. A plain `just test interop`
selects Rust only; use `--all` for the cross-language matrix. Each harness's
README describes its prerequisites and scope.

## Editing documentation

Edit the feature page under `doc/`; use
[doc/AGENTS.md](https://github.com/moq-dev/moq/blob/main/doc/AGENTS.md) for the
boundary between an overview and a reference. For a new page, give it a title
and description, link it from the relevant index, and add it to the sidebar in
`doc/.vitepress/config.ts` so readers and agents can find it.

```bash
bun run --cwd doc dev       # preview the site
bun run --cwd doc check     # type-check, test, and build, including dead-link checks
```

`just check` includes the documentation build when the site changes. The build
also generates the [markdown pages and agent index](/setup/agent#reading-the-docs).
Edit protocol sources in `drafts/`; `doc/draft/` is generated from them.
The [JS API reference](/lib/js/api/) is generated from the packages' TSDoc; the dev
server reuses the last one until a package changes, or always with
`MOQ_API_REFERENCE=regenerate`.
Package API documentation stays beside the source. If you change a binding's
code sample, its language check compiles the sample too.

## Debugging

```bash
RUST_LOG=debug just            # structured logs
RUST_LOG=moq_net=trace just    # one crate
RUST_BACKTRACE=1 just          # panic backtraces
```

The relay's [HTTP endpoints](/bin/relay/http) list announced broadcasts and
fetch groups with `curl`, which is the quickest way to see what a relay holds.

## Windows

On WSL, use the Nix dev shell as on Linux. If you cloned with
`core.autocrlf=true` before the repository enforced LF line endings, make a fresh clone before
running `just install`. CRLF line endings in an older checkout can break Nix
builds and shell scripts, and prevent reuse of cached builds.

Nix isn't available on native Windows, so `.\sh\setup.bat` installs the toolchain with
winget: Git, Rust, Bun, Node, just, CMake, FFmpeg, and the Visual Studio Build Tools.
Run it from an Administrator terminal on a fresh machine, and re-run it after
reopening the terminal if it reports tools missing from `PATH`.

`bun install` normally builds `@moq/libav`, the Opus and AAC decoder behind the
WebCodecs fallback, with Nix. On Windows it downloads the published package of
the same version instead, and fails until npm has that version.

Run `just` recipes from **Git Bash**, not PowerShell or `cmd`: they need
`bash`. `just dev` probes for a free TCP and UDP port starting at 4443.

If a rebuild fails with "Access is denied", stop your previous demo with Ctrl+C
in its console. To run it in the background from PowerShell, save the Git Bash
process at launch and stop only its tree when you're done.

```powershell
$demo = Start-Process "$env:ProgramFiles\Git\bin\bash.exe" -ArgumentList '-c "just dev"' -PassThru
# Later, in the same PowerShell session
if (!$demo.HasExited) { taskkill /PID $demo.Id /T /F }
```

## Before opening a pull request

```bash
just fix
just ci
```

`just ci` runs the merge queue's gate for the selected scope. See
[Checks and tests](#checks-and-tests) for targeted checks while iterating.

See [CONTRIBUTING.md](https://github.com/moq-dev/moq/blob/main/CONTRIBUTING.md)
for branch targeting, commit messages, and reviews, and [Agent setup](/setup/agent)
if an AI coding agent is doing the work.
