# [M] Diff-scope repo lints, tooling tests, and rustdoc; replace remark-cli with rumdl

## Goal

Cut repo-wide lint, tooling-test, and `cargo doc` CPU by 5-15x on typical PRs: diff-scope `biome`, `shell`, `markdown`, `toml`, `nix`, `justfile`, and `check tooling` (`just gh test`) to changed files/scripts (keeping full-repo sweeps on `--all` and shared config edits), replace Node `remark-cli` with Rust `rumdl`, and scope `cargo doc` in `just rs lint` to crates whose public items or doc comments actually changed (with content-hashed pass reuse).

Non-goals: weakening `--all` / `just gate` full-repository checks; building a cross-repo Rust workspace hygiene linter inside `moq` (filed upstream as [kixel-ai/quest#1785](https://github.com/kixel-ai/quest/issues/1785)); blocking on `quest.toml` remote caching (which lands separately via [quest-task-cache](/quest/0.22.0/quest-task-cache.md) and [quest-task-cache-remote](/quest/0.22.0/quest-task-cache-remote.md)).

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU):

- ✅ Lift the `quest.toml` hold now AND diff-scope `sh/dispatch.sh` lints/tooling immediately so doc and script PRs drop from 78-172 CPU-s to <5 CPU-s right away while `quest.toml` local+remote caching rolls out (rejected: `quest.toml` only without diff-scoping; keeping the `quest.toml` hold).
- ✅ Adopt Rust `rumdl` to replace Node `remark-cli` for Markdown linting (cutting `check markdown` from 6-18s wall to <0.2s and removing the Node/remark install tax on doc-only PRs) (rejected: keeping `remark-cli`).

Baseline (2026-12-10 audit):

- A 1-file doc PR (`#11254`, `AGENTS.md`, run `48612643825`) burned **78 CPU-s** (`biome` 29s, `shell` 21s, `markdown` 14s, `gh` 9s) because empty-scope modules scan every file in the repository on every PR.
- `check tooling` (`.github/justfile:72-138`) burns **93-172 CPU-s** on every PR touching any `sh/` script, `Cargo.toml`, `Cargo.lock`, `flake.lock`, or `justfile` because it runs all 48 subprocess-heavy test files unconditionally (`sh/dispatch-query.test.py` alone invokes `nix` 45x, `git` 24x, `cargo` 12x).
- `cargo doc --locked --no-deps` in `rs/justfile:70` takes **83-131s wall** per `check rs` run under `CI_STRICT`, bypasses `mbx` on all 42-43 `rustdoc` invocations, and runs on every transitive dependent crate even when only private bodies changed.

Implementation steps:

1. **Diff-scope repo-wide formatters/linters (`sh/dispatch.sh`, `sh/shell.sh`, `sh/js/biome.sh`, `sh/markdown.sh`)**:
   - Pass the changed file list (filtered by extension) to `biome`, `shellcheck`/`shfmt`, `taplo`, `nixfmt`, `just --fmt`, and Markdown linting when `$all` is unset; fall back to the full repository when `--all` is passed or when the linter's own config changes (`biome.jsonc`, `.taplo.toml`, `.rumdl.toml` / `.remarkrc.mjs`, `sh/shell.sh`, etc.).
   - Skip a linter module completely when zero changed files match its extensions or config.
2. **Replace `remark-cli` with `rumdl`**:
   - Add `rumdl` to `flake.nix` (`lintDeps`), configure `.rumdl.toml` matching the active `.remarkrc.mjs` rules (consistent style, duplicate headings, undefined references, line-length / list-indent equivalents), remove `remark-*` devDependencies from root `package.json`, and update `sh/markdown.sh` and `sh/dispatch.sh` (dropping the `sh/js/install.py frozen` prerequisite from `check:markdown`).
   - Verify `rumdl check` passes cleanly across the whole tree and catches an intentional broken reference / duplicate heading.
3. **Scope `check tooling` (`.github/justfile` `test`)**:
   - Add a lightweight selector for `just gh test` that maps changed files under `sh/`, `bench/`, `packaging/`, `infra/`, and `test/smoke/` to their owning `*.test.{py,ts,sh}` files (running the full 48-test suite only on `--all` or shared harness changes like `sh/test_env.py`, `sh/dispatch.sh`, `sh/changed.sh`, `sh/local.*`, `justfile`, `.github/`).
4. **Scope `cargo doc` in `sh/rs/select.sh` / `rs/justfile`**:
   - Narrow `cargo doc --locked --no-deps` to selected crates whose changed files touch `pub` declarations, `#[doc` / `///` / `//!` doc comments, `README.md` / `doc/` included via `include_str!`, or `Cargo.toml` metadata (plus direct dependents when a crate's `pub` signatures changed, so broken intra-doc links in dependents are still caught); run full-selection `cargo doc` on `--all`.
   - Record before/after CPU-s and wall-s on a 1-file doc edit, a 1-script `sh/` edit, and a private-body Rust edit; add selector tests in `sh/dispatch-query.test.py` and `sh/rs/select.test.py`.

Public API: none. Wire: none.

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - complements diff-scoping with content-addressed local+remote task caching
- [kixel-ai/quest#1785](https://github.com/kixel-ai/quest/issues/1785) - upstream single-pass Rust workspace hygiene linter
