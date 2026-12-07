# [L] Re-split legacy m3 top-level quests (0-9 and a-g)

## Goal

Every unclaimed top-level quest `quest/m3/[0-9a-g]*.md` (excluding `audit-*.md`
and `README.md`) whose `Required` prerequisites allow moving is classified by
release compatibility and downstream importance and moved into `0-urgent`,
`0.22.x`, `0.22.x-later`, `0.23.0`, `0.23.0-wire`, `0.24.0`, or `parked`.

## Plan

Follow the shared rubric, downstream consumer map, and mechanical rules in
[resplit-milestones](/quest/0.22.x/resplit-milestones/README.md).

Scope:
- Top-level files matching `quest/m3/[0-9a-g]*.md` (including digit-prefixed
  files such as `3115-moqsink-the-publication-has-no-generation-so-a-flush.md`),
  **excluding** `quest/m3/audit-*.md` (owned by
  [release-and-audits](/quest/0.22.x/resplit-milestones/release-and-audits.md)).
  Touch no subdirectories and no files outside `[0-9a-g]*.md`.

Notes:
- Watch for breaking API quests (`error-matches.md`, `ffi-exporter.md`,
  `gateway-import-export-align.md`, `capture-list.md`, etc.) vs patch-safe
  additive features and bug fixes (`api-audit-rust-and-ffi-fixes.md`,
  `archive-*`, `audio-*`, `cpal-alsa-runtime.md`, `go-module-proxy.md`, etc.).
- Skip any quest currently claimed by an open PR (`quest mv` refuses it) or
  carrying a `Required` link to a quest still in `m1`/`m3` (such as
  `/quest/m3/release/cut.md` or a quest in `[h-z]*.md`), and list skipped paths
  in the PR body for the closing sweep.
- If `quest/m3/gpu-ci.md` moves, update its path in
  `sh/gh/test-inventory.allow` in the same PR.
- Move with `quest mv` and verify with `quest check` and `just check`.
