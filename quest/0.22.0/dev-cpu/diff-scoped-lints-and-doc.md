# [M] Scope repo lints, replace remark-cli with rumdl, and cache rustdoc

## Goal

Cut repo-wide lint, tooling-test, and `cargo doc` CPU by 5-15x on typical PRs without dropping coverage: give empty-scope repo lint modules (`biome`, `shell`, `markdown`, `toml`, `nix`, `justfile`) explicit diff-scoped selection (including extensionless shell scripts via `shfmt -f`) and scope `check tooling` (`just gh test`) to affected scripts until `quest.toml` takes over per-task caching, replace Node `remark-cli` with Rust `rumdl` (matching active `.remarkrc.mjs` rules), and cache `cargo doc` passes by per-crate content+dependency digest (never skipping crates via fragile line-content heuristics).

Non-goals: weakening `--all` / `just gate` full-repository checks; tightening Markdown lint policy silently beyond `.remarkrc.mjs`; building a cross-repo Rust workspace hygiene linter inside `moq` (filed upstream as [kixel-ai/quest#1785](https://github.com/kixel-ai/quest/issues/1785)); blocking on `quest.toml` remote caching (which lands separately via [quest-task-cache](/quest/0.22.0/quest-task-cache.md) and [quest-task-cache-remote](/quest/0.22.0/quest-task-cache-remote.md)).

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU):

- ✅ Lift the `quest.toml` hold now AND diff-scope `sh/dispatch.sh` lints/tooling immediately so doc and script PRs drop from 78-172 CPU-s to <5 CPU-s right away while `quest.toml` local+remote caching rolls out (rejected: `quest.toml` only without diff-scoping; keeping the `quest.toml` hold).
- ✅ Adopt Rust `rumdl` to replace Node `remark-cli` for Markdown linting (cutting `check markdown` from 6-21s wall to <0.2s and removing the `bun install` + Node tax on doc-only PRs) (rejected: keeping `remark-cli`).

Baseline (2026-12-10 audit):

- A 1-file doc PR (`#11254`, `AGENTS.md`, run `48612643825`) burned **78 CPU-s** (`biome` 29s, `shell` 21s, `markdown` 14s, `gh` 9s) because empty-scope modules scan every file in the repository on every PR.
- `check tooling` (`.github/justfile:72-138`) burns **93-172 CPU-s** on every PR touching any `sh/` script, `Cargo.toml`, `Cargo.lock`, `flake.lock`, or `justfile` because it runs all 48 subprocess-heavy test files unconditionally (`sh/dispatch-query.test.py` alone invokes `nix` 45x, `git` 24x, `cargo` 12x).
- `cargo doc --locked --no-deps` in `rs/justfile:70` takes **83-131s wall** per `check rs` run under `CI_STRICT` and bypasses `mbx` on all 42-43 `rustdoc` invocations.

Implementation steps:

1. **Diff-scope repo-wide formatters/linters (`sh/dispatch.sh`, `sh/shell.sh`, `sh/js/biome.sh`, `sh/markdown.sh`)**:
   - Replace empty module scopes on `biome`, `markdown`, `toml`, `nix`, and `justfile` with explicit file/config scope patterns, and pass only the matching changed files when `$all` is unset (falling back to the whole repository on `--all` or when a linter's own config changes: `biome.jsonc`, `.taplo.toml`, `.rumdl.toml`, `sh/shell.sh`, etc.).
   - For `shell`: retain extensionless shell scripts (such as `test/smoke/clients/docker/moq` and `test/smoke/clients/docker/moq-relay`) by running the existing `shfmt -f` discovery on changed paths (never filtering solely by `.sh` extension) and falling back to full-repo scan on `--all` or `sh/shell.sh` edits.
2. **Replace `remark-cli` with `rumdl`**:
   - Add `rumdl` to `flake.nix` (`lintDeps`), configure `.rumdl.toml` to match the **active** rules in `.remarkrc.mjs` and `.remarkignore` (note: `.remarkrc.mjs:7-9` explicitly disables `maximum-line-length`, `no-duplicate-headings`, and `no-undefined-references`, so carry over that exact parity rather than silently tightening Markdown policy), remove `remark-*` devDependencies from root `package.json`, and update `sh/markdown.sh` and `sh/dispatch.sh` (dropping `sh/js/install.py frozen` from `check:markdown`).
   - Verify `rumdl check` passes cleanly across the whole tree and catches an intentional formatting/lint error covered by the carried-over rules.
3. **Keep `check tooling` scoping minimal so it does not duplicate `quest.toml`**:
   - In `.github/justfile` `test`, map single-script changes under `sh/`, `bench/`, `packaging/`, `infra/`, and `test/smoke/` to their matching `*.test.{py,ts,sh}` file (falling back to the full 48-test suite on `--all` or changes to shared harnesses/configs like `sh/test_env.py`, `sh/dispatch.sh`, `sh/changed.sh`, `sh/local.*`, `justfile`, `.github/`, `Cargo.*`, `flake.*`, and always keeping the swole pin-parity test reachable when `flake.lock` swole changes). Once [quest-task-cache](/quest/0.22.0/quest-task-cache.md) lands, express fine-grained per-test ownership in `quest.toml` `paths`/`inputs` instead of maintaining two selectors.
4. **Content-hashed `cargo doc` reuse (no line-content heuristic)**:
   - Keep `sh/rs/select.sh`'s exact selected crate closure for `cargo doc --locked --no-deps` so private-item renames referenced by `///` intra-doc links and transitive re-export links (e.g., `moq-tokio` linking `kixel-net` through `moq-net`'s `pub use`) are never missed.
   - Cache passing per-crate `cargo doc` verdicts by a content digest of the crate's source files, `Cargo.toml`, `RUSTDOCFLAGS`, `rustdoc -vV`, and its transitive dependency `rmeta`/source digests (in the persistent target/cache dir locally and on self-hosted queue runners, and later through `quest test` remote cache), so crates whose sources and dependency interfaces are unchanged since their last green `rustdoc` pass skip re-invoking uncached `rustdoc`.
   - Record before/after CPU-s and wall-s on a 1-file doc edit, a 1-script `sh/` edit, and a warm Rust edit; add selector tests in `sh/dispatch-query.test.py` and `sh/rs/select.test.py`.

Public API: none. Wire: none.

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - complements diff-scoping with content-addressed local+remote task caching
- [kixel-ai/quest#1785](https://github.com/kixel-ai/quest/issues/1785) - upstream single-pass Rust workspace hygiene linter
