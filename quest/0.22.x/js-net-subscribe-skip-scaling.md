# [S] Keep js/net SUBSCRIBE_SKIP handling O(1) with a waiting reader

## Goal

In `js/net`, handling one `SUBSCRIBE_SKIP` while a read waits costs the same (O(1) / flat) however many gaps are already open, demonstrated by a benchmark swept over gap count.

Non-goals: changing public `@moq/net` APIs or wire protocols; changing Rust `moq-net` (covered by [moq-dev/moq#12978](https://github.com/moq-dev/moq/pull/12978) and `track_sparse_poll` in `rs/moq-net/benches/track.rs`).

## Plan

Decided 2026-12-22 (afk, /quest-afk): plan `js/net` `SUBSCRIBE_SKIP` scaling fix with a swept gap-count benchmark as low-priority work in `0.22.x` (alternatives: close because [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) retires the JS protocol port; fold into [moq-dev/moq#13080](https://github.com/moq-dev/moq/pull/13080)).

Verified triage measurements on `origin/main` (not covered by [moq-dev/moq#12978](https://github.com/moq-dev/moq/pull/12978), which is Rust-only, or [moq-dev/moq#13080](https://github.com/moq-dev/moq/pull/13080), which addresses memory rather than CPU):

- Cost through a `Front` (and plain reader: 2.6 s at 4,000 skips) is flat up to ~3,000 gaps (~18-24 us/skip), then climbs steeply (3,500 gaps: 311 us/skip; 4,095 gaps: 752 us/skip; 6,000 gaps: 1,849 us/skip). With no read waiting, 4,000 skips take only 31-34 ms.
- At 4,000 skips, 92% of time is spent in `#askFills` (`js/net/src/track.ts:6785`) and 65% in `#landing` (`js/net/src/track.ts:2978`, alongside `owedRuns` at `js/net/src/track.ts:2898` and `#unjudged` at `js/net/src/track.ts:5404`).

Steps:

1. **Explain the ~3,000-gap cliff first:** profile and trace `#askFills`, `#landing`, `owedRuns`, `#unjudged`, and the arrival/drop run structures around 3,000 gaps to establish the exact cause of the sudden transition from flat ~18-24 us/skip to quadratic growth.
2. **Add a swept gap-count benchmark:** `js/net/src/lite/proofs.test.ts` is not on `main`; build the repro and rerunnable benchmark under `js/net/bench/` from the helpers in `js/net/src/lite/tail.test.ts`, comparing with the Rust `track_sparse_poll` benchmark at `rs/moq-net/benches/track.rs:1626`. Sweep gap count across the flat and cliff regimes (both with a pending `recvGroup()` through `Front`/plain reader and with no read waiting) and record the baseline.
3. **Make per-skip work flat with open gaps:** fix the root cause so each incoming `SUBSCRIBE_SKIP` does O(1) work while a read waits rather than re-walking accumulated open gaps in `#askFills` / `#landing` / `owedRuns`, preserving exact skip, drop, fill, expiry, and `Front` resume semantics.
4. **Verify:** confirm the swept benchmark stays flat across gap counts (including 4,095 and 6,000 gaps), add a regression test, and run `js/net` tests and `just check`.

Public API: none. Wire: none.

## Closes

- [#13102](https://github.com/moq-dev/moq/issues/13102)

## Related

- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - superseded once hand-written `js/net` retires
