# [S] Split doc/bin/cli.md into per-verb pages and bench/README.md into per-suite READMEs

## Goal

Eliminate recurring merge conflicts in the two highest-churn documentation ledgers (`doc/bin/cli.md` and `bench/README.md`) by keeping `doc/bin/cli.md` as the `/bin/cli` overview linking per-verb subpages (`doc/bin/cli/*.md`, glob-verified by `rs/moq-cli/src/docs_test.rs`) and splitting `bench/README.md` into a concise index linking per-suite `bench/<suite>/README.md` docs.

Non-goals: dropping CLI flag verification (`docs_test.rs`) or breaking existing `/bin/cli` site URLs; altering `rs/kuic`'s fork docs (updated in `/quest/0.22.x/agent-prose/docs-links-and-cleanup.md`).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` merge-conflict audit): ✅ keep `doc/bin/cli.md` as `/bin/cli` overview + per-verb subpages (`doc/bin/cli/*.md`, glob-checked by `rs/moq-cli/src/docs_test.rs`) and split `bench/README.md` into `bench/<suite>/README.md` (rejected: keeping `doc/bin/cli.md` as one monolithic page).

Implementation:

1. **Split `doc/bin/cli.md` into `/bin/cli` overview + per-verb subpages (`doc/bin/cli/*.md`)**:
   - Keep `doc/bin/cli.md` at `/bin/cli` as a short overview covering command grammar, global flags, and links to per-verb subpages (e.g., `doc/bin/cli/import.md`, `doc/bin/cli/export.md`, `doc/bin/cli/play.md`, `doc/bin/cli/auth.md`, `doc/bin/cli/inspect.md`, and any remaining verb groups such as capture/transcode/archive/cluster).
   - Register the new subpages in `doc/.vitepress/config.ts` / `sidebar.ts` and update internal links/anchors across `doc/`, `rs/moq-cli/`, and `quest/` that pointed to moved sections of `doc/bin/cli.md`.
   - Update `rs/moq-cli/src/docs_test.rs` to glob `doc/bin/cli.md` and `doc/bin/cli/*.md` so every CLI verb's documented flags and examples remain checked against `--help` automatically.
   - Update `sh/dispatch.sh` (`module rs`) and `sh/rs/reads.sh` / `sh/rs/select.test.py` so edits to `doc/bin/cli/*.md` select `moq-cli`'s `docs_test` just like `doc/bin/cli.md`.
2. **Split `bench/README.md` (~86 KB) into overview + per-suite `bench/<suite>/README.md`**:
   - Keep `bench/README.md` as a concise harness overview (shared runner commands, locking, and index links) and move suite-specific documentation into per-suite READMEs (`bench/browser/README.md`, `bench/fanout/README.md`, `bench/cc-sim/README.md`, `bench/workloads/README.md`, and dedicated per-suite files for headless JS / kuic / weekly-trends / edit-loop sections as appropriate).
   - Update all internal references to `bench/README.md` anchors across `doc/`, `flake.nix`, `bench/`, and `quest/` (preserving or updating every cited anchor).
3. **Verify**:
   - Run `cargo test -p moq-cli docs_test`, VitePress doc/sidebar/fragment/llms checks (`just js check`), `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Add sh/docs-links.py, fix stale crate/site docs, replace kuic carried-changes ledger with UPSTREAM.md, and retire stale .github/ audits](/quest/0.22.x/agent-prose/docs-links-and-cleanup.md) - drops `rs/kuic` local-changes ledger and adds `sh/docs-links.py`
