# [M] Re-split legacy m5 into parked and versioned milestones

## Goal

Every quest and epic in `quest/m5/` (90 quests: 5 epics and 70 top-level
quests) is reviewed against `moq.pro` and `kixel.ai` consumers and moved to
`parked` (default) or promoted to `0.22.x` / `0.22.x-later` / `0.23.0` /
`0.23.0-wire` / `0.24.0` if it gained an active consumer, leaving `quest/m5/`
ready for retirement.

## Plan

Follow the shared rubric and mechanical rules in
[resplit-milestones](/quest/0.22.x/resplit-milestones/README.md).

Because `parked` sorts after `m0`-`m5` in `comparePaths`, moving quests from
`m5` to `parked` can run immediately in parallel with the `m3` batches without
violating any cross-milestone `Required` link.

Notes:
- Most `quest/m5/` items (outside-world waits and speculative features with no
  active consumer) move directly to `quest/parked/`.
- Check whether any `m5` item now has an active `moq.pro` `m1`-`m3` or
  `kixel.ai` `m1`-`m2` consumer that warrants promotion (for example,
  `relay-handoff-webrtc.md`, `e2ee/`, `gpu-release.md`, `audio-visqol.md`),
  respecting prerequisite clamping if its `Required` target has not left `m3` or
  `m4` yet.
- Update `sh/gh/test-inventory.allow` in the same PR when `video-hardware.md`
  and `carla-bridge.md` move.
- Move with `quest mv` and verify with `quest check` and `just check`.
