# 0.22.0: bug fixes, development velocity, and release ports

## Goal

Patch-safe bug fixes, regressions, development velocity (CI cost and latency,
local dev-loops, test pruning, signal-only flakes, and test-harness guardrails),
post-`0.22.0` release wrap-up, recurring on-demand cuts, and `release` backport
ports for the `0.22` line (no public API breaks and no wire changes).

## Plan

Runs first after `0` ahead of `0.22.x` additive work so velocity improvements,
shipped-code fixes, and backports land quickly without blocking `release` (only
`0` gates releases).

Decided 2026-12-10 (maintainer, `/quest-plan` backlog audit): ✅ place
development-velocity quests (`dev-loops`, `prune-tests`, `deny-host-wall`,
`ci-*`, `test-flakes-N`, `interop-green`) in `0.22.0` alongside shipped-code
fixes and release ports, moving non-bug docs/cleanups out to `0.22.x`
(rejected: adding a separate `0-velocity` milestone; leaving velocity behind
`0.22.0` in `0.22.x`).

Decided 2026-12-12 (maintainer, `/quest-plan` on prioritizing verification): ✅
promote the core verification wave (`formal-invariants/`, `send-credit-machine`,
`drill-sensitivity-coverage`, `sim-assertions`, `sim-adversarial-sweep`,
`sim-metamorphic-cache`, `cluster-fault-schedules`, `relay-soak`,
`audio-bufferbloat-av`, `watch-av-replay-gate`, `js-verify-bfs`, and
`tsan-ffi-media-relay`) into `0.22.0` ahead of `0.22.x` additive work, leaving
gateway/JS parser fuzzers and later verification waves (`kuic-cc-sim`, `ts-verify`, `video-quality`) in `0.22.x` (rejected: promoting
only 6 quests; leaving verification in `0.22.x`; promoting parser fuzzers too).

Completed 2026-12-28 in [the cache-oracle sweep bug cleanup](https://github.com/moq-dev/moq/pull/14816)
after all seventeen child fixes landed on `main`. The merge gate replays the
pinned corpus under its default FIFO settings and under random scheduling with
probe mode and seed `1759502628`. Nightly's replay gate from
[#14647](https://github.com/moq-dev/moq/pull/14647) covers the corpus under
three seeds. The broader random sweep still has the separate
[#14495](https://github.com/moq-dev/moq/issues/14495) follow-up.

Completed 2026-12-28 in [the io_uring soak fix](https://github.com/moq-dev/moq/pull/14856).
The relay soak checks the UDP pools against their configured ceiling and
keeps the 12 KiB/s live-heap limit on the remaining allocations.

Completed 2026-12-28 in [#14850](https://github.com/moq-dev/moq/pull/14850).
File playback drains queued audio and video when a publisher finishes and
disconnects immediately. (The former `0.24/strict-tests/` Vango Rust test
migration epic was retired 2027-01-02 in favor of the full native Rattle exit
and `kixel-ai/snek#936` tracked in
[crates-io-linked-mir2rs-publish.md](/quest/parked/rattle-native-exit/crates-io-linked-mir2rs-publish.md).)

Completed 2026-12-28: the test-flakes-11 epic. All four child fixes landed on
`main`: [#14854](https://github.com/moq-dev/moq/pull/14854) (JS history reads),
[#14860](https://github.com/moq-dev/moq/pull/14860) (CLI testsrc relay),
[#14861](https://github.com/moq-dev/moq/pull/14861) (HLS startup seek), and
[#14884](https://github.com/moq-dev/moq/pull/14884) (HLS cold playlist stall).

Place a quest here when it fixes a bug or regression in shipped code, improves
development velocity or test/CI confidence (including the prioritized core
verification wave above), wraps up the `0.22.0` cut, or ports
a fix onto `release`, makes no public API break and no wire change (as
[Releases](/RELEASE.md#releases) defines them), and has no `Required`
prerequisite in a later milestone. After the next breaking cut publishes and
moves the recurring on-demand cut into its successor fixes milestone (such as
`0.23.0/release/cut.md`), retire this milestone with `quest rm` once empty.
