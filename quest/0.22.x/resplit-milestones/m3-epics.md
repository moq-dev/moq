# [L] Re-split legacy m1 and m3 epics into versioned milestones

## Goal

Every unclaimed quest in `quest/m1/` (4 files) and every unclaimed non-release
epic in `quest/m3/` (32 epics, excluding `quest/m3/release/`) whose `Required`
prerequisites have moved or sit in the same batch is classified and moved into
`0-urgent`, `0.22.x`, `0.22.x-later`, `0.23.0`, `0.23.0-wire`, `0.24.0`, or
`parked`.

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

Follow the shared rubric and mechanical rules in
[resplit-milestones](/quest/0.22.x/resplit-milestones/README.md).

Scope:
- `quest/m1/*.md` (all 4 quests: `audit-ci.md`, `audit-invariants.md`,
  `kt-ffi-secrets-backport.md`, `srt-handshake-panics.md`; skip claimed ones).
- All 32 subdirectories under `quest/m3/` **except** `quest/m3/release/` (owned
  by [release-and-audits](/quest/0.22.x/resplit-milestones/release-and-audits.md)):
  `agent`, `agent-instructions`, `c`, `cache-routing`, `ci`, `cluster-routing`,
  `embedder-slots`, `formal-invariants`, `idle-conn-memory`, `interop-green`,
  `kixel-net`, `kuic-cc-sim`, `kuic-perf`, `landing-counts`, `layers`,
  `obs-moq-video`, `one-port`, `probe`, `proxy`, `qos`, `quic-multipath`,
  `route-health`, `stats`, `transcribe`, `ts-export-bugs`, `ts-import-bugs`,
  `ts-verify`, `unbounded-groups`, `vendor-sync`, `video-frame-drops`,
  `video-quality`, `webrtc`.

Concrete placement checks:
- Read each epic's `README.md` and children before choosing its target
  milestone, checking whether any child breaks a public API (`0.23.0`) or the
  wire (`0.23.0-wire`).
- Leave `kixel-net/` and `c/` if their `Required` links still point to
  `/quest/m3/release/cut.md` or `/quest/m3/ffi-exporter.md`, and leave any epic
  that currently has an open claim PR (`agent`, `cluster-routing`,
  `obs-moq-video`, `quic-multipath`, `transcribe`, `ts-export-bugs`,
  `ts-import-bugs`, `unbounded-groups`, `video-quality`, or `m1/audit-ci`,
  `m1/audit-invariants`) unless its claim has already merged or closed.
- Move with `quest mv` and verify with `quest check` and `just check`. Record
  any skipped epics/quests (and why) in the PR body so the closing sweep picks
  them up cleanly.
