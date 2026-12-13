# [L] Re-split legacy m3 epics into versioned milestones

## Goal

Every unclaimed non-release epic in `quest/m3/` (listed under Scope, excluding
`quest/m3/release/`) whose `Required` prerequisites have moved or sit in the
same batch is classified and moved into `0`, `0.22.0`, `0.22.x`, `0.23`,
`0.24`, or `parked`.

## Plan

Settled decisions (2026-12-08, [moq-dev/moq#11169](https://github.com/moq-dev/moq/pull/11169),
updated 2026-12-10 backlog audit):
- ✅ Simplify milestones to `0` (release blockers), `0.22.0` (patch-safe fixes,
  development velocity, and release ports), `0.22.x` (patch-safe additive
  features, scale, and hardening), `0.23` (all breaking API and wire changes
  together, blocked on `0.22.0` and `0.22.x` and parked until
  `phase = "breaking"`), `0.24` (next cycle, blocked on `0.23`), and `parked`,
  with two `RELEASE.md` / `version.json` phases (`additive` and `breaking`),
  and decouple re-split from [moq-dev/moq#10802](https://github.com/moq-dev/moq/pull/10802)
  into batched triage quests.

Follow the shared rubric and mechanical rules in
[resplit-milestones](/quest/0.22.0/resplit-milestones/README.md).

Scope:
- All 27 subdirectories under `quest/m3/` **except** `quest/m3/release/`,
  `quest/m3/c/`, and `quest/m3/vendor-sync/` (owned by
  [release-and-audits](/quest/0.22.0/resplit-milestones/release-and-audits.md)):
  `agent`, `agent-instructions`, `cache-routing`, `ci`, `embedder-slots`,
  `formal-invariants`, `idle-conn-memory`, `interop-green`, `kixel-net`,
  `kuic-cc-sim`, `kuic-perf`, `landing-counts`, `layers`, `obs-moq-video`,
  `one-port`, `probe`, `proxy`, `qos`, `quic-multipath`, `route-health`, `stats`,
  `transcribe`, `ts-verify`, `unbounded-groups`, `video-frame-drops`,
  `video-quality`, `webrtc` (`m1` is already retired; `proxy` stays
  parked/waiting on `kixel.ai` until its `## Waiting` clears).

Concrete placement checks:
- Read each epic's `README.md` and children before choosing its target
  milestone, checking whether any child breaks a public API or the wire (`0.23`),
  fixes shipped code or improves development velocity (`0.22.0`, including `ci/`
  and `interop-green/` once unclaimed), or adds patch-safe features/hardening
  (`0.22.x`).
- Leave `kixel-net/` and `c/` if their `Required` links still point to
  `/quest/m3/release/cut.md` or `/quest/m3/ffi-exporter.md`, and leave any epic
  that currently has an open claim PR (`agent`, `ci`, `obs-moq-video`,
  `quic-multipath`, `transcribe`, `unbounded-groups`, `video-quality`) unless
  its claim has already merged or closed.
- Move with `quest mv` and verify with `quest check` and `just check`.
  `quic-multipath/failover-and-api.md` and `quic-multipath/paths-linux.md`
  each carry a breaking change (`Transmit`'s local handle in kuic and in
  kuic-sock), so they go to `0.23`, not `0.22.x`. When moving
  `failover-and-api.md`, promote its link in
  `/quest/0.24/quic-multipath-receive-ts.md` from `## Related` to `## Required`.
  Record any skipped epics/quests (and why) in the PR body so the closing sweep
  picks them up cleanly.
