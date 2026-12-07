# Re-split legacy m1-m5 quests into version-named milestones

## Goal

Every quest from legacy `m1`, `m3`, `m4`, and `m5` is classified by release
compatibility and downstream importance into `0-urgent`, `0.22.x`,
`0.22.x-later`, `0.23.0`, `0.23.0-wire`, `0.24.0`, or `parked`, `0.24.0` and
`parked` carry their steady-state `Required` gates, all live non-quest path
references stay valid, and empty legacy `m1`, `m3`, `m4`, and `m5` directories
are retired with `quest rm` (`m0` and `m2` are already retired).

Non-goals: changing code or `version.json`, closing or preempting open claim
PRs, or modifying `moq.pro` or `kixel.ai` quest trees.

## Plan

### Shared classification rubric (for every batch in this epic)

Classify each quest by **release compatibility** first (per
[Releases](/RELEASE.md#releases)), then by **downstream importance**:

1. **`0-urgent`**: release blockers, red release-check suites, `kuic`
   landing-count regressions, and urgent fixes that cannot wait for their
   milestone, breaking or not.
2. **`0.22.x`** (Wave 1 patch-safe: no public API break and no wire change):
   - Post-`0.22.0` release wrap-up, recurring on-demand cut, and `release`
     backport ports.
   - Shipped-code bug fixes and high-impact additive features that `moq.pro`
     `m1`-`m2` (Kick A/V launch, IVS compat, credit window, zero-drop deploys)
     or `kixel.ai` `m1` (robot fleets, bonding) wait on: `transcribe`,
     `cluster-routing`, `embedder-slots/drain-exempt`, `relay-handoff-routes`,
     `hls-archive-vod`, `archive-dvr`, `payload-send-counter`, RTMP forward,
     PSI cache eviction, keep-alive jitter, archive finish/handoff,
     `quic-multipath`, `quic-path-return`, `route-health`,
     `tls-any-client-cert`, `ts-import-bugs`, `ts-export-bugs`,
     `srt-handshake-panics`.
3. **`0.22.x-later`** (Wave 2 patch-safe: no public API break and no wire
   change):
   - Next-horizon downstream features that `moq.pro` `m3` (`qos`, `stats`,
     `session-outcome-records`, `one-port`, `uring-demux`, `rate-websocket`,
     `rtc-pacing`, `srt-rate-handle`, `route-wakes`, `cache-routing`,
     `gpu-health`, LL-HLS, CMAF-to-fMP4 remux, ML-DSA JWT) or `kixel.ai` `m2`
     (`quic-address-discovery`, `relay-one-socket`, Linux/ALSA capture,
     `capture-cursor`, `capture-portal-session`, `hang-thumbnail`,
     `quic-deadline`, `quic-multipath-redundancy`, unpublished `moq-e2ee`
     format) wait on.
   - Active correctness, formal verification (`formal-invariants`, `kla`,
     Kani/TSan), fuzzing, simulation (`sim-adversarial-sweep`,
     `cluster-fault-schedules`, `kuic-cc-sim`), UX quality (`video-quality`,
     `video-frame-drops`), agent guardrails, signal-only flake tracking
     (`interop-green`, `test-flakes-N`), CI cost (`ci`), recurring audits, and
     relay/transport performance work.
4. **`0.23.0`** (breaking API, CLI, config, env-var, or binding change with no
   wire change):
   - Includes `ffi-exporter`, `c/`, `embedder-slots` breaking children
     (`cid-generator`, `external-sockets`), `gateway-import-export-align`,
     `error-matches`, `moq-tokio-bin-split`, `kio-drop-model`, and non-wire
     breaking fixes or removals.
5. **`0.23.0-wire`** (any wire-changing or combined API+wire quest for `0.23`):
   - Includes `kixel-net` (`kixel-01-wip` and `moq-lite-08-wip`, unless a pure
     API prerequisite clearly belongs in `0.23.0`), `unbounded-groups`,
     `session-handover`, and any other `moq-lite-08-wip` / catalog / container
     format break.
6. **`0.24.0`** (next cycle and low-priority work nobody waits on yet):
   - Benchmarks, speculative optimizations, tooling, and lower-priority
     features (most of legacy `m4`), plus `/quest/0.24.0/cycle-cut.md`,
     post-publication proofs whose artifacts the breaking cut will publish
     (`c-publish.md`), and breaking retirements that wait on those proofs
     (`c-retire.md`).
7. **`parked`** (outside-world waits and speculative ideas with no named
   consumer):
   - Most of legacy `m5`, plus any stale speculative quests from `m3`/`m4`.

### Mechanical rules for every batch

- Move quests and epics with `quest mv` so internal `/quest/...` links rewrite
  automatically. Keep epics intact in the milestone their outcome needs (unless
  an epic cleanly splits into a patch-safe part and a breaking part, as with
  `embedder-slots/drain-exempt` vs `cid-generator` and `external-sockets`).
- **Prerequisite clamping:** `quest check` rejects any `Required` link pointing
  to a later milestone (`0-urgent < 0.22.x < 0.22.x-later < 0.23.0 <
  0.23.0-wire < 0.24.0 < m1..m5 < parked`). Every moved quest must land no
  earlier than its latest `Required` prerequisite. Because legacy `m1`/`m3`/`m4`
  sort after `0.24.0`, skip any quest whose `Required` target is still in
  `m1`/`m3`/`m4` (either claimed by an open PR or owned by another unmerged
  batch) and leave it for the closing sweep below.
- **Claimed quests:** `quest mv` refuses quests claimed by an open PR. Skip
  currently claimed quests (and any epic holding a claimed child) and leave them
  in `m1`/`m3` for the closing sweep once their PRs merge or release.
- **Non-quest references:** if a moved quest is named in
  `sh/gh/test-inventory.allow` (`vaapi-render-tests.md`, `gpu-ci.md`,
  `video-hardware.md`, `carla-bridge.md`), update its path there in the same PR
  (and update any other non-quest hits `quest mv` reports for that file).
- Verify every batch PR with `quest check` and `just check`.

### Closing work (this README, after all child batches merge)

1. Sweep any quests still left in `quest/m1/`, `quest/m3/`, `quest/m4/`, and
   `quest/m5/` (previously skipped due to open claim PRs or cross-batch
   `Required` dependencies) using the rubric above. If any legacy quest is still
   actively claimed by an open PR, record a `## Waiting` item on that PR or
   finish moving all unclaimed quests first.
2. Confirm `quest/0.23.0/` and `quest/0.23.0-wire/` each hold at least one
   quest and `/quest/0.24.0/cycle-cut.md` exists, then:
   - Replace `quest/0.24.0/README.md`'s temporary `## Parked` section with
     `## Required` pointing to `/quest/0.23.0/README.md` and
     `/quest/0.23.0-wire/README.md`.
   - Replace `quest/parked/README.md`'s temporary `## Parked` section with
     `## Required` pointing to `/quest/0.24.0/cycle-cut.md`.
3. Run `git grep 'quest/m[0-5]/'` across the whole repository and
   `git grep -E '\bm0\b' -- quest/` and update:
   - every live non-quest path reference (including `sh/gh/test-inventory.allow`,
     `test/mesh-replay/script.toml`, `test/quic-interop/cases.toml`,
     `.claude/skills/`, `flake.nix`, `bench/README.md`, `infra/README.md`,
     `BREAKING.md`, `.github/`, `sh/`, and source `#[ignore]` / comment paths
     in `rs/` and `js/`), and
   - any remaining active prose inside `quest/` that still tells implementers to
     file release blockers into or gate on retired `m0`/`quest/m0/` instead of
     `0-urgent`,
   leaving only historical commit-pinned blob URLs, dated historical decision
   entries, changelogs, and unit-test fixtures (`sh/changed.test.py`,
   `sh/dispatch-query.test.py`, `sh/gh/test-inventory.test.py`).
4. Retire empty legacy milestones `m1`, `m3`, `m4`, and `m5` with `quest rm`
   (once no open PR claims remain on them; `m0` and `m2` are already retired),
   and remove the legacy drain note from [quest/README.md](/quest/README.md).
5. Run `quest check` and `just check`.
