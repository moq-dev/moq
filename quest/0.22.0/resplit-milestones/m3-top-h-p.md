# [L] Re-split legacy m3 top-level quests (h-p)

## Goal

Every unclaimed top-level quest `quest/m3/[h-p]*.md` whose `Required`
prerequisites allow moving is classified by release compatibility and kind and
moved into `0`, `0.22.0`, `0.22.x`, `0.23`, `0.24`, or `parked`.

## Plan

Follow the shared rubric, downstream consumer map, and mechanical rules in
[resplit-milestones](/quest/0.22.0/resplit-milestones/README.md).

Scope:
- Top-level files matching `quest/m3/[h-p]*.md`. Touch no subdirectories and no
  files outside `[h-p]*.md`.

Notes:
- Watch for `0.22.0` shipped bug fixes (`hls-*`, `ietf-*`, `js-*`, `lite06-*`,
  `mp4-*`, `publish-*`) vs `0.22.x` additive features and hardening
  (`hls-archive-vod.md`, `idle-expiry-evicted.md` (patch-safe deprecation pass;
  removal happens in `remove-deprecated-apis.md`),
  `non-live-track-retention.md`, `js-verify-bfs.md`, `js-tail-*`, `obs-*`) vs
  `0.23` breaking API and wire changes (`kio-drop-model.md`,
  `moq-tokio-bin-split.md`, `moq-wire-crate.md`).
- Skip any quest currently claimed by an open PR or carrying a `Required` link
  to a quest still in `m1`/`m3`, and list skipped paths in the PR body for the
  closing sweep.
- Move with `quest mv` and verify with `quest check` and `just check`.
