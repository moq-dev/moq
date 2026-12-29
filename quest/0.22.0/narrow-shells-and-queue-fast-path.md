# [S] Trim narrow Nix dev shells and redundant merge-queue work

## Goal

Make narrow Nix dev shells (`.#rs`, `.#js`) self-sufficient for typical Rust-only and JS-only agent workflows without activating Playwright browsers, JDK 17, Gradle 8, Go, Ruby/xml2rfc, OpenTofu, and Zig in every worktree, and eliminate redundant Nix shell startup and unnecessary rustdoc wipes in `.github/workflows/queue-build.yml`.

Non-goals: dropping tools from `devShells.default`, changing Kixel Queue's own batching/speculation architecture in `kixel-ai/quest`, or weakening any merge-queue check.

## Plan

Identified in the 2026-12-28 resource and concurrency audit:

- `flake.nix:885-908` bundles every repository toolchain into `devShells.default`, and `flake.nix:482-492` only exports `QUEST_DEV_SHELL` when `full = true`. Narrow `.#rs` and `.#js` shells (`flake.nix:866-880`) omit lightweight repo-wide linters (`ruff`, `taplo`, `rumdl`, `shellcheck`, `shfmt`, `nixfmt`, `biome`) that `sh/dispatch.sh` runs on every diff, forcing local `just check` / `just ci` and `quest test` back into `devShells.default`.
- `.github/workflows/queue-build.yml:136-143` invokes `nix develop --command just ci "$BASE"` and immediately invokes a second `nix develop --command just rs nvidia-affected "$BASE"` just to compute a boolean output.
- `.github/workflows/queue-build.yml:101` unconditionally runs `rm -rf target/doc target/check-doc/doc` on every merge group to guard against truncated files from cancelled runs, throwing away reusable rustdoc output even after clean runs.

### Settled design

1. **Make `.#rs` and `.#js` viable for scoped `just check` on standard code diffs**:
   - Add lightweight repo-wide lint tools (`shellcheck`, `shfmt`, `taplo`, `rumdl`, `ruff`, `nixfmt`, and `biome` once packaged in `lintDeps`) to `.#rs` and `.#js` in `flake.nix` so standard Rust-only diffs (under `rs/<crate>/src`, excluding diffs that select `tooling` via `Cargo.toml` or FFI bindings via `rs/moq-ffi/`) and JS-only diffs (under `js/<pkg>/src`) run `just check` cleanly inside a narrow shell. Keep heavy toolchains scoped: Playwright browsers only in `.#js`/`.#default`, and JDK/Gradle/Go/uniffi-bindgen/Ruby/OpenTofu/Zig only in `.#ffi`/`.#drafts`/`.#infra`/`.#default`. (`just ci` with `CI_STRICT=1` continues to use `.#default` because `gh` and `api_diff` require `actionlint`, `zizmor`, and `cargo`.)
   - Verify with `python3 sh/dev-loops.py shells` that `.#rs` and `.#js` remain dramatically smaller and faster to evaluate/enter than `.#default`, and ensure `sh/dispatch.sh` admits `.#rs` and `.#js` cleanly on those scoped `just check` diffs.
2. **Remove redundant work in `.github/workflows/queue-build.yml`**:
   - Compute the `nvidia` affected output *before* `Check` (or via a lightweight host script using `git`/`jq` without a second `nix develop` startup), keeping `exec nix develop --command just ci "$BASE"` as the final `exec` of `Check` so cancellation `TERM` still reaches `just` directly and the dispatcher prints unfinished lanes cleanly.
   - Replace the unconditional `rm -rf target/doc target/check-doc/doc` with a marker file inside the kept `target/` written before **every** step that builds rustdoc (`Check` on `main` and `Gate` on `release`) and cleared in a later success-only step (because both `Check` and `Gate` use `exec` and cannot clear a marker after themselves), wiping `target/doc` and `target/check-doc/doc` only when the marker indicates the previous group was interrupted or failed.

### Verification

- Run `python3 sh/dev-loops.py shells HEAD rs js` and record closure path count, NAR MiB, and eval/develop timings.
- Verify a Rust-only diff passes `nix develop .#rs -c just check` and a JS-only diff passes `nix develop .#js -c just check`.
- Run `just gh check` (`actionlint`, `zizmor`, `workflow-security.test.ts`), `nix flake check`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Decouple biome and tooling checks from bun install and enable Bun cache hardlinking](/quest/0.22.0/decouple-biome-and-js-install.md) - packages `biome` in `lintDeps` so narrow shells run `just biome` without `node_modules`
- [moq's release checks take about 20 minutes](/quest/0.24/release-checks-fast.md) - parallelizes and caches the slow release-gate suites
