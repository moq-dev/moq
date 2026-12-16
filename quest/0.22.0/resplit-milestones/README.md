# Re-split legacy m3-m5 quests into version-named milestones

## Goal

Every quest from legacy `m3`, `m4`, and `m5` is classified by release
compatibility and kind into `0`, `0.22.0`, `0.22.x`, `0.23`, `0.24`, or
`parked`, `parked` carries its steady-state `Required` gate on
`/quest/0.24/cycle-cut.md`, all live non-quest path references stay valid, and
empty legacy `m3`, `m4`, and `m5` directories are retired with `quest rm`
(`m0`, `m1`, and `m2` are already retired).

Non-goals: changing code or `version.json`, closing or preempting open claim
PRs, or modifying `moq.pro` or `kixel.ai` quest trees.

## Plan

### Shared classification rubric (for every batch in this epic)

Classify each quest by **release compatibility** first (per
[Releases](/RELEASE.md#releases)), then by **fixes vs additive vs next cycle**:

1. **`0`**: release blockers, red release-check suites, `kuic` landing-count
   regressions, and urgent fixes that cannot wait for their milestone, breaking
   or not.
2. **`0.22.0`** (patch-safe fixes, development velocity, prioritized core verification, and release ports: no
   public API break and no wire change):
   - Bug fixes and regressions in shipped code (such as `ts-import-bugs`,
     `ts-export-bugs`, PSI cache eviction, keep-alive jitter, and shipped crash
     or protocol fixes, including WebRTC, MediaCodec input drops, stalled
     ended-track reads and BBR3 pacing collapse).
   - Development velocity and test/CI confidence (`ci/`, `interop-green/`,
     `test-flakes-N`, local dev-loops, test pruning, and test-harness
     guardrails; also move `quest/0.22.x/test-flakes-6/` into `0.22.0` once
     [moq-dev/moq#11238](https://github.com/moq-dev/moq/pull/11238) merges).
   - Prioritized core verification wave (decided 2026-12-12): `formal-invariants/`,
     `send-credit-machine`, `drill-sensitivity-coverage`, `sim-assertions`,
     `sim-adversarial-sweep`, `sim-metamorphic-cache`, `cluster-fault-schedules`,
     `relay-soak`, `audio-bufferbloat-av`, `watch-av-replay-gate`, `js-verify-bfs`,
     and `tsan-ffi-media-relay` (including test/sim-only additive macros in `kio`
     with zero API break).
   - Post-`0.22.0` release wrap-up, recurring on-demand cut, and `release`
     backport ports.
3. **`0.22.x`** (patch-safe additive: no public API break and no wire change):
   - Additive features that downstream consumers wait on (`transcribe`,
     `cluster-routing`, `embedder-slots/drain-exempt`, `relay-handoff-routes`,
     `hls-archive-vod`, `archive-dvr`, `payload-send-counter`, RTMP forward,
     archive finish/handoff, `layers`, `quic-path-return`,
     `tls-any-client-cert`, `qos`, `stats`,
     `session-outcome-records`, `session-handover`, `tracks-limit`,
     `one-port`, `uring-demux`, `rate-websocket`,
     `rtc-pacing`, `srt-rate-handle`,
     `gpu-health`, LL-HLS, CMAF-to-fMP4 remux, ML-DSA JWT,
     `quic-address-discovery`, `relay-one-socket`, Linux/ALSA capture,
     `capture-cursor`, `capture-portal-session`, `hang-thumbnail`,
     `quic-deadline`, unpublished `moq-e2ee` format).
   - Remaining verification, hardening, and quality work outside the prioritized
     `0.22.0` core verification wave (`kla-non-core`, `kuic-cc-sim`, `ts-verify`,
     gateway/JS parser fuzzing, `video-quality`, `unbounded-groups`,
     `route-health` validation and private kuic multipath hardening), agent
     guardrails, recurring audits, and relay/transport performance work.
4. **`0.23`** (all breaking changes: API, CLI, config, env-var, binding, and
   wire):
   - Breaking API changes (`ffi-exporter`, `c/`, `embedder-slots` breaking
     children `cid-generator` and `external-sockets`, `error-matches`,
     `moq-tokio-bin-split`, `kio-drop-model`, the route-health standby bindings,
     the `quic-multipath` path API and Linux driver, and their dependents).
   - Wire-changing and combined API+wire work (`kixel-net` for `kixel-00-wip`
     and `moq-lite-08-wip`, `cache-routing`, `ts-descriptor-in-place`, and any
     catalog or container format break). The `agent` epic requires Hang
     rendition windows in this milestone. Place `route-wakes` here too because
     it requires `cache-routing`.
5. **`0.24`** (next cycle and low-priority work nobody waits on yet):
   - Benchmarks, speculative optimizations, tooling, and lower-priority
     features (most of legacy `m4`), plus `/quest/0.24/cycle-cut.md`,
     post-publication proofs whose artifacts the breaking cut will publish
     (`c-publish.md`), and breaking retirements that wait on those proofs
     (`c-retire.md`).
6. **`parked`** (outside-world waits and speculative ideas with no named
   consumer):
   - Most of legacy `m5`, plus any stale speculative quests from `m3`/`m4`.

### Mechanical rules for every batch

- Move quests and epics with `quest mv` so internal `/quest/...` links rewrite
  automatically. Keep epics intact in the milestone their outcome needs (unless
  an epic cleanly splits into a patch-safe part and a breaking part, as with
  `embedder-slots/drain-exempt` vs `cid-generator` and `external-sockets`).
- **Prerequisite clamping:** `quest check` rejects any `Required` link pointing
  to a later milestone (`0 < 0.22.0 < 0.22.x < 0.23 < 0.24 < m3..m5 < parked`).
  Every moved quest must land no earlier than its latest `Required`
  prerequisite. Because legacy `m3`/`m4` sort after `0.24`, skip any quest
  whose `Required` target is still in `m3`/`m4` (either claimed by an open
  PR or owned by another unmerged batch) and leave it for the closing sweep
  below.
- **Claimed quests:** `quest mv` refuses quests claimed by an open PR. Skip
  currently claimed quests (and any epic holding a claimed child) and leave them
  in `m3` for the closing sweep once their PRs merge or release.
- **Non-quest references:** if a moved quest is named in
  `sh/gh/test-inventory.allow` (`vaapi-render-tests.md`, `gpu-ci.md`,
  `video-hardware.md`, `carla-bridge.md`), update its path there in the same PR
  (and update any other non-quest hits `quest mv` reports for that file).
- Verify every batch PR with `quest check` and `just check`.

### Closing work (this README, after all child batches merge)

1. Sweep any quests still left in `quest/m3/`, `quest/m4/`, and
   `quest/m5/` (previously skipped due to open claim PRs or cross-batch
   `Required` dependencies), plus `quest/0.22.x/test-flakes-6/` into `0.22.0`
   once [moq-dev/moq#11238](https://github.com/moq-dev/moq/pull/11238) merges,
   using the rubric above. If any legacy quest is still
   actively claimed by an open PR, record a `## Waiting` item on that PR or
   finish moving all unclaimed quests first. Leave `quest/m3/proxy/README.md`
   at that exact path until its downstream wait clears. Its absence signals
   that PROXY shipped. Follow its deletion plan before retiring `m3`.
2. Confirm `quest/0.23/` holds at least one quest (the `## Required` chain
   already blocks `0.23` on `0.22.0` and `0.22.x`, and `0.24` on `0.23`) and
   `/quest/0.24/cycle-cut.md` exists, then replace `quest/parked/README.md`'s
   temporary `## Waiting` section with `## Required` pointing to
   `/quest/0.24/cycle-cut.md`.
3. Run `git grep 'quest/m[0-5]/'` across the whole repository and
   `git grep -E '\bm0\b' -- quest/` and update:
   - every live non-quest path reference (including `sh/gh/test-inventory.allow`,
     `test/mesh-replay/script.toml`, `test/quic-interop/cases.toml`,
     `.claude/skills/`, `flake.nix`, `bench/README.md`, `infra/README.md`,
     `.github/`, `sh/`, and source `#[ignore]` / comment paths
     in `rs/` and `js/`), and
   - any remaining active prose inside `quest/` that still tells implementers to
     file release blockers into or gate on retired `m0`/`quest/m0/` or
     `0-urgent`/`quest/0-urgent/` instead of `0`,
   leaving only historical commit-pinned blob URLs, dated historical decision
   entries, changelogs, and unit-test fixtures (`sh/changed.test.py`,
   `sh/dispatch-query.test.py`, `sh/gh/test-inventory.test.py`).
4. Retire empty legacy milestones `m3`, `m4`, and `m5` with `quest rm`
   (once no open PR claims remain on them; `m0`, `m1`, and `m2` are already
   retired), and remove the legacy drain note from [quest/README.md](/quest/README.md).
5. Run `quest check` and `just check`.
