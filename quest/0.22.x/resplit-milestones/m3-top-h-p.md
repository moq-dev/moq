# [L] Re-split legacy m3 top-level quests (h-p)

## Goal

Every unclaimed top-level quest `quest/m3/[h-p]*.md` whose `Required`
prerequisites allow moving is classified by release compatibility and downstream
importance and moved into `0-urgent`, `0.22.x`, `0.22.x-later`, `0.23.0`,
`0.23.0-wire`, `0.24.0`, or `parked`.

## Plan

Follow the shared rubric, downstream consumer map, and mechanical rules in
[resplit-milestones](/quest/0.22.x/resplit-milestones/README.md).

Scope:
- Top-level files matching `quest/m3/[h-p]*.md`. Touch no subdirectories and no
  files outside `[h-p]*.md`.

Notes:
- Watch for Wave 1 `0.22.x` downstream priorities (`hls-archive-vod.md`,
  `idle-expiry-evicted.md` (patch-safe deprecation pass; removal happens in
  `remove-deprecated-apis.md`), `non-live-track-retention.md`, shipped bug fixes
  in `hls-*`, `ietf-*`, `js-*`, `lite06-*`, `mp4-*`, `publish-*`) vs Wave 2
  `0.22.x-later` hardening/scale (`js-verify-bfs.md`, `js-tail-*`, `obs-*`) vs
  `0.23.0` breaking API (`kio-drop-model.md`,
  `moq-tokio-bin-split.md`, `moq-wire-crate.md`) vs `0.23.0-wire` wire changes.
- Skip any quest currently claimed by an open PR or carrying a `Required` link
  to a quest still in `m1`/`m3`, and list skipped paths in the PR body for the
  closing sweep.
- Move with `quest mv` and verify with `quest check` and `just check`.
