# [M] Eliminate O(G) per-packet hot paths in js/hang Consumer and delayed-audio test overhead

## Goal

Fix the O(G) per-packet scans and per-group churn in `js/hang/src/container/consumer.ts` (plus `#behind()` scale lookup and `#gap` allocation from [#15237](https://github.com/moq-dev/moq/pull/15237)), remove the per-quantum Promise/allocation overhead in `js/net/src/fixture.test-util.ts` and `js/watch/src/delayed-audio.test.ts` so both the `100 ms` link cases from [#15204](https://github.com/moq-dev/moq/issues/15204) and local cases pass comfortably under 5 s on busy hosts, and restore a 20 ms single-packet-group delayed-audio simulation test matching `rs/moq-watch/src/player/test/delayed.rs`.

Non-goals: raising Bun's 5 s test timeout or adding retries; changing `@moq/hang` or `@moq/watch` public APIs or wire formats; rewriting `js/hang` into Rattle here (tracked in [rattle-mux](/quest/0.24/rattle-mux/README.md)).

## Plan

Decided 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ fix `js/hang` `Consumer`'s O(G) per-packet hot paths and the `delayed-audio` test quantum overhead in `test-flakes-16` and restore a 20 ms single-packet-group test, rather than letting [#15244](https://github.com/moq-dev/moq/pull/15244) mask production overhead while leaving [#15204](https://github.com/moq-dev/moq/issues/15204)'s `100 ms` link case unchanged (rejected: reverting `#15244` outright; leaving `Consumer` perf until Rattle playout cutover).

### Verified baseline on `main`

- [#15244](https://github.com/moq-dev/moq/pull/15244) changed `js/watch/src/delayed-audio.test.ts` from 20 ms local audio groups to `audioGroup = latency ? 200 : JOIN.asMillis()` (`100 ms`). For `latency = 100`, groups were already `200 ms`, so the `100 ms` link case reported in `#15204` did not change at all, while cutting local group count 5x masked real production O(G) overhead whenever a publisher uses 20 ms single-packet groups (as `rs/moq-watch/src/player/test/delayed.rs` still tests).
- `js/hang/src/container/consumer.ts`:
  - At 20 ms groups with `LAG = 4000 ms` (or `DELAY_MAX = 10_000 ms`), `#groups` holds 200–500 groups simultaneously.
  - `#look()` (`:881-910`) scans all `#groups` and invokes `#updateBuffered()` (`:908`, `:1722-1755`), which scans all `#groups` and reallocates `BufferedRanges` on every decoded packet AND again on every `next()` read (`:1443, :1471, :1506`).
  - `#checkMaxDelay()` (`:1132-1228`) scans all `#groups` on every ahead decode; `#groups.shift()` (`:1203, :1260, :1277, :1485, :1628`) is O(G) per retired group.
  - `#behind()` (`:1706-1713`) reads `const scale = this.#groups[0]?.scale;` only from the head group; if `groups[0]` finished empty or has not decoded a frame yet while `groups[1..]` have `scale`, `largest` is `undefined` and `#behind()` under-reports lag.
  - `#gap` (`:600`) copies `new Set(this.#gap).add(cause)` on every skipped/shed group in a burst even though `#gap` is private and cleared on handoff.
- `js/watch/src/delayed-audio.test.ts:171-190` & `js/net/src/fixture.test-util.ts:21-29`: `live().play()` runs 375 `await advance(QUANTUM_MS)` steps per simulated second (7,500–11,250 steps per test), allocating `Promise.allSettled([work])` wrappers and running `device.refresh()` on every quantum.

### Steps

1. **Profile and eliminate O(G) per-packet hot paths in `js/hang/src/container/consumer.ts`:**
   - Replace O(G) `#groups.shift()` with a head-indexed queue/ring (matching `js/watch/src/video/decoder.ts`'s `#head` queue) and avoid rescanning all `#groups` in `#look()`, `#checkMaxDelay()`, and `#updateBuffered()` on every packet (update buffered ranges incrementally or lazily on dirty flag when subscribed/read, rather than reallocating on every `next()` and decode).
   - Fix `#behind()` (`:1706-1713`) to resolve `scale` from the first buffered group with a known `scale` (or cache the track's last observed `scale`), and mutate `#gap` in place (`:600`) instead of copying a new `Set` per skipped/shed group.
   - Add targeted unit tests in `js/hang/src/container/consumer.test.ts` covering `#behind()` when `groups[0]` has no decoded frame yet and high-group-count (`200+` buffered groups) throughput.
2. **Cut per-quantum harness overhead in `js/watch/src/delayed-audio.test.ts` and `js/net/src/fixture.test-util.ts`:**
   - Eliminate unnecessary per-quantum Promise wrapper allocations and redundant work in `delayed-audio.test.ts` / `fixture.test-util.ts` while preserving every `steady()`, `forward()`, `silent()`, and delay assertion.
3. **Restore 20 ms single-packet-group coverage & verify:**
   - Restore at least one 20 ms single-packet-group delayed-audio simulation test in `js/watch/src/delayed-audio.test.ts` (matching `rs/moq-watch/src/player/test/delayed.rs`) so 20 ms group churn stays covered.
   - Measure before/after wall time across all tests in `js/watch/src/delayed-audio.test.ts` (including the `100 ms` link cases and the restored `20 ms` group case) and record the numbers in PR `## Validation`.
   - Run `just js fast hang`, `just js fast watch`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Quarantined tests hold up under load](/quest/0.22.0/test-flakes-16/README.md) - parent flake epic
- [#15204](https://github.com/moq-dev/moq/issues/15204) - Bun 5 s timeout flake report including the `100 ms` link case
- [#15244](https://github.com/moq-dev/moq/pull/15244) - reduced local group frequency without fixing `Consumer` or the `100 ms` link case
- [#15237](https://github.com/moq-dev/moq/pull/15237) - introduced `#behind()` scale lookup and `#gap` copy
