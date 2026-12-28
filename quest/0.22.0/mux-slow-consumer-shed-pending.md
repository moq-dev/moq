# [S] Shed stale pending groups for continuously polling slow consumers

## Goal

A slow `moq_mux::container::Consumer` that keeps polling stays bounded near its configured `max_delay` across all exporters (including RTMP and HLS) by shedding undelivered pending groups that aged out while waiting, while still finishing any already-started group whole and preserving fault and gap accounting.

Non-goals: adding a per-player rate cap in `moq_rtmp::Server`, stopping pulls from `moq_net::track::Ordered`, or changing public API or wire behavior.

## Plan

Decided 2026-12-28 (triage, `/quest-import`): ✅ re-judge undelivered groups in `moq_mux::container::Consumer::pending` against `max_delay` as newer groups arrive or as the reader advances to them (rejected: adding a per-player rate cap in `moq_rtmp::Server`, which fixes only one exporter at the wrong layer; stopping pulls from `Ordered`, which shifts the unbounded backlog into the transport cache).

### Root cause

- `rs/moq-mux/src/container/consumer.rs:66-69` already documents the contract: the consumer passes over each group that fell the subscription's `max_delay` behind while waiting, so a decoder slower than media rate does not fall behind without bound.
- `rs/moq-mux/src/container/consumer.rs:1588-1603`: `poll_pull` invokes `self.shed(held, payload, waiter)` only when a new group arrives at the back of `self.pending`.
- `rs/moq-mux/src/container/consumer.rs:1679-1724`: inside `shed`, line 1702 (`if held.is_some_and(|held| group.start <= held) && !(group.unjudged && group.delivered == 0) { break; }`) stops the reverse scan at `held`. Any group that was fresh when it arrived and stays undelivered (`group.delivered == 0`) while the slow consumer drains earlier groups is never re-judged as later groups arrive or as time advances, so `pending` grows and playback lags without bound.

### Changes

1. **Re-judge undelivered pending groups in `rs/moq-mux/src/container/consumer.rs`**:
   - Allow `shed` (lines 1679-1724) and/or group advancement in `poll_read` to re-judge undelivered groups (`group.delivered == 0`) that were previously fresh once newer groups or wall/media age push them past `budget`.
   - Never interrupt a group whose delivery has already begun (`group.delivered > 0`) under this check; let already-started groups finish whole under the existing stalled-group rules.
   - Preserve every invariant of `discard` / `discard_front` / `discard_fault` / `skip` (`rs/moq-mux/src/container/consumer.rs:1766-1820`): faults already discovered on a skipped group (or timestamp rewind below the latest delivered floor) must still surface rather than being silently dropped, and `backlog`/`passed`/`unproven` gap accounting must stay intact.
2. **Simulated-clock regression tests**:
   - Add deterministic simulated-clock tests in `rs/moq-mux` covering:
     - a slow consumer polling continuously at half media rate stays bounded near `max_delay` instead of falling behind without bound;
     - an already-started group (`delivered > 0`) finishes whole even while newer groups arrive and stale undelivered groups behind it are shed;
     - recovery when the consumer catches back up to real-time rate;
     - fault preservation when a malformed undelivered group is shed.
   - Add a regression test in `rs/moq-rtmp` (e.g., `rs/moq-rtmp/tests/receive.rs` or unit test) exercising a slow RTMP receiver consuming from `moq_mux::container::Consumer` so exporter-level behavior is verified end-to-end.
   - Run `just check`.

Public API: none. Wire: none.

## Closes

- [#14821](https://github.com/moq-dev/moq/issues/14821)
