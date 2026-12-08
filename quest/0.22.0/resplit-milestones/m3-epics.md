# [L] Re-split legacy m1 and m3 epics into versioned milestones

## Goal

Every unclaimed quest in `quest/m1/` (4 files) and every unclaimed non-release
<<<<<<< HEAD:quest/0.22.0/resplit-milestones/m3-epics.md
epic in `quest/m3/` (32 epics, excluding `quest/m3/release/`) whose `Required`
prerequisites have moved or sit in the same batch is classified and moved into
`0`, `0.22.0`, `0.22.x`, `0.23`, `0.24`, or `parked`.
=======
epic in `quest/m3/` (listed under Scope, excluding `quest/m3/release/`) whose
`Required` prerequisites have moved or sit in the same batch is classified and moved into
`0-urgent`, `0.22.x`, `0.22.x-later`, `0.23.0`, `0.23.0-wire`, `0.24.0`, or
`parked`.
>>>>>>> 7a9b6bbae86fb419cdef76e837194895167e278e:quest/0.22.x/resplit-milestones/m3-epics.md

## Plan

Settled decisions (2026-12-06, maintainer `/quest-plan`):
- ✅ Version-named milestones in two-wave `0.22.x` (`0.22.x` high-priority
  additive features/fixes, `0.22.x-later` second-wave additive + scale +
  hardening), then `0.23.0` (breaking API, parked until `phase = "api"`),
  `0.23.0-wire` (breaking wire, parked until `phase = "wire"`), `0.24.0`, and
  `parked` (rejected: keeping `m0`-`m5`; single `0.22.x` wave; `later` instead
  of `0.24.0`; combining `0.23.0` and `0.23.0-wire`).
- ✅ Re-split decoupled from [moq-dev/moq#10802](https://github.com/moq-dev/moq/pull/10802)
  into batched triage quests (rejected: one 790-file PR; keeping re-split inside
  `#10802`).

Superseded 2026-12-08 (maintainer, [moq-dev/moq#11169](https://github.com/moq-dev/moq/pull/11169)):
- ✅ Simplify milestones to `0` (release blockers, replacing `0-urgent`),
  `0.22.0` (patch-safe fixes and release ports), `0.22.x` (patch-safe additive
  features, scale, and hardening), `0.23` (all breaking API and wire changes
  together, blocked on `0.22.0` and `0.22.x` and parked until
  `phase = "breaking"`), `0.24` (next cycle, blocked on `0.23`), and `parked`,
  and collapse `RELEASE.md` / `version.json` to two phases (`additive` and
  `breaking`) (rejected: keeping `-later` and `-wire`; dropping `0` and gating
  `release` on `0.22.0`; keeping a separate mid-cycle API phase).

Follow the shared rubric and mechanical rules in
[resplit-milestones](/quest/0.22.0/resplit-milestones/README.md).

Scope:
- `quest/m1/*.md` (all 3 quests: `audit-ci.md`, `audit-invariants.md`,
  `kt-ffi-secrets-backport.md`; skip claimed ones).
- All 29 subdirectories under `quest/m3/` **except** `quest/m3/release/` (owned
  by [release-and-audits](/quest/0.22.0/resplit-milestones/release-and-audits.md)):
  `agent`, `agent-instructions`, `c`, `cache-routing`, `ci`, `embedder-slots`,
  `formal-invariants`, `idle-conn-memory`, `interop-green`, `kixel-net`,
  `kuic-cc-sim`, `kuic-perf`, `landing-counts`, `layers`, `obs-moq-video`,
  `one-port`, `probe`, `proxy`, `qos`, `quic-multipath`, `route-health`, `stats`,
  `transcribe`, `ts-verify`, `unbounded-groups`, `vendor-sync`,
  `video-frame-drops`, `video-quality`, `webrtc`.

Concrete placement checks:
- Read each epic's `README.md` and children before choosing its target
  milestone, checking whether any child breaks a public API or the wire (`0.23`),
  fixes shipped code (`0.22.0`), or adds patch-safe features/hardening (`0.22.x`).
- Leave `kixel-net/` and `c/` if their `Required` links still point to
  `/quest/m3/release/cut.md` or `/quest/m3/ffi-exporter.md`, and leave any epic
  that currently has an open claim PR (`agent`, `obs-moq-video`,
  `quic-multipath`, `transcribe`, `unbounded-groups`, `video-quality`, or
  `m1/audit-ci`, `m1/audit-invariants`) unless its claim has already merged or closed.
- Move with `quest mv` and verify with `quest check` and `just check`. Record
  any skipped epics/quests (and why) in the PR body so the closing sweep picks
  them up cleanly.
