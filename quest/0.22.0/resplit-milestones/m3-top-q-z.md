# [L] Re-split legacy m3 top-level quests (q-z)

## Goal

Every unclaimed top-level quest `quest/m3/[q-z]*.md` whose `Required`
prerequisites allow moving is classified by release compatibility and kind and
moved into `0`, `0.22.0`, `0.22.x`, `0.23`, `0.24`, or `parked`.

## Plan

Follow the shared rubric, downstream consumer map, and mechanical rules in
[resplit-milestones](/quest/0.22.0/resplit-milestones/README.md).

Scope:
- Top-level files matching `quest/m3/[q-z]*.md` (excluding `README.md`). Touch
  no subdirectories and no files outside `[q-z]*.md`.

Notes:
- Check each quest's API, wire impact and prerequisites against the code.
  Shipped RTMP, SRT and TS fixes belong in `0.22.0`. Additive features
  (`tracks-limit.md`, `session-handover.md`) and hardening belong in `0.22.x`.
  The catalog change in `ts-descriptor-in-place.md` belongs in `0.23`.
  Both text export follow-ups require `/quest/0.23/text-export.md`.
- Skip any quest currently claimed by an open PR or carrying a `Required` link
  to a quest still in `m3` (including `uring-demux.md` while `one-port` is
  there). List skipped paths in the PR body for the closing sweep.
- If `quest/m3/vaapi-render-tests.md` moves, update its path in
  `sh/gh/test-inventory.allow` in the same PR.
- Move with `quest mv` and verify with `quest check` and `just check`.
