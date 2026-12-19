# [M] Remeasure TS and SRT egress order and switch skipping() if ascending wins

## Goal

Remeasure MPEG-TS, MPEG-TS `--passthrough`, and SRT egress oldest-first against newest-first across the full narrow-path, outage, and short-delay matrix now that an oldest-first backlog no longer ends the export as source clock drift ([#12261](https://github.com/moq-dev/moq/pull/12261)), and switch `skipping()` to playback-budget-derived oldest-first delivery in the same PR if ascending keeps its advantage (or document why descending stays if not).

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12300](https://github.com/moq-dev/moq/issues/12300)): ✅ fold `#12300` into this quest to run its full narrow-path, outage, short-delay SRT, and `--passthrough` matrix and switch `skipping()` to playback-budget-derived oldest-first delivery if ascending retains its advantage, or document why descending stays (rejected: separate quest, Close for now).

Measurement matrix (both oldest-first and newest-first):
- Repeat [#11871](https://github.com/moq-dev/moq/pull/11871)'s narrow paths with the 9.95 Mb/s multiplex at 100 ms RTT: 6 Mb/s FIFO (96 packets) and 8 Mb/s FIFO (128 packets) at 5.75 s delay, plus 11.71 s delay at 8 Mb/s.
- Measure the 9–14 s outage at 2 s, 5.75 s, and 11.71 s delays.
- Cover short-delay SRT (~1 s) and `--passthrough` (which uses the same `skipping()`).
- Report per cell: startup loss, later video loss (seconds of the 36 s clip), skips, and failures separately.
- `test/ts/run.sh` currently has `--rate` and `--queue` (moq-shaper runs 25 ms each way) but no RTT setting, no SRT egress, and no delivery-order switch for `skipping()` in `rs/moq-mux/src/container/ts/export.rs`, so add those first.

Prior baseline from #12261 (TS only, 50 ms RTT, userspace moq-shaper 192 ms queue, one run per cell via `test/ts/run.sh --hrd --duration 36 --rate {6,8}000000 --queue 192ms --delay 5.75s`, seconds of the 36 s clip missing):

| Order | 6 Mb/s | 8 Mb/s |
|---|---|---|
| newest first (main's TS/SRT order) | 18.8 s | 11.2 s |
| oldest first, before #12261 | 13.0 s | failed: `-171879.4 ppm off ours` |
| oldest first, with #12261 (head 1b0808a) | 13.0 s | 2.0 s |

Newest-first started 6 s later (8.48 s vs 2.48 s) because it strands the joined group.

Switch if ascending keeps its advantage:
- Derive delivery order from the effective playback budget in `rs/moq-mux/src/container/source.rs` instead of the explicit override in `delivery` (`skipping()` in `rs/moq-mux/src/container/ts/export.rs`).
- Keep zero-delay descending, live-edge joins, replay bounds, and resume cursors intact, and update the subscription assertions in `rs/moq-mux/src/container/ts/export_test.rs`.
- If descending wins on part of the matrix, keep descending and record the full table and rationale in the PR and code comment.

Public API: none. Wire: none.

## Closes

- [#12300](https://github.com/moq-dev/moq/issues/12300)
