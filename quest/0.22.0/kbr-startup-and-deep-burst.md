# [M] Reject token-bucket bursts in Startup, deep buckets, and post-drop carryover

## Goal

Keep KBR's reported bandwidth estimate from inflating on token-bucket bursts in the remaining cases after [#13187](https://github.com/moq-dev/moq/pull/13187) (senders light from their first byte while still in Startup, token buckets deeper than 32 KiB, links that drop to a bucket near the allowance, and busy-phase carryover on 5 Mbps / 32 KiB / 20 ms links) by replacing the fixed 32 KiB `BURST_ALLOWANCE` with a learned per-path burst depth, while preserving every existing probe and recovery budget (`OVERHEAD` 0.10, `RISE` 5 s, `Watch`, and `Ladder`).

Non-goals: changing BBR's pacing model, relaxing existing budgets, adding public API or wire format changes, or changing other congestion controllers.

## Plan

Imported 2026-12-22 from [#13255](https://github.com/moq-dev/moq/issues/13255).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13255](https://github.com/moq-dev/moq/issues/13255)):
- ✅ Plan one `[M]` quest in `0.22.0` waiting on [#13187](https://github.com/moq-dev/moq/pull/13187) (`bbr3-probe-burst-estimate.md`) covering all three cases (Startup burst, >32 KiB bucket depth, post-drop carryover) plus the 5 Mbps / 32 KiB / 20 ms carryover case, replacing the fixed 32 KiB `BURST_ALLOWANCE` with learned per-path depth (starting at 32 KiB, growing when a raise collapses back once the bucket drains, resetting on path change) and allowing a brief single-probe overshoot while learning a bucket deeper than 32 KiB (never <=32 KiB) (rejected: zero overshoot at any depth; splitting Startup out; closing `#13255`).
- ✅ If a case cannot meet every existing budget (`OVERHEAD` 0.10, `RISE` 5 s), land the cases that pass all budgets and report/escalate any remaining tradeoff back to the maintainer rather than holding everything (rejected: holding the whole quest).

Verified context on `origin/main` and [#13187](https://github.com/moq-dev/moq/pull/13187):
- `rs/kongest/src/rate.rs:212-242`: `Sample::from_ack` computes `delivered / interval` (line 231), so a refilled token-bucket burst produces a rate sample near `burst / RTT`.
- `rs/kongest/src/bbr3/mod.rs`: `update_max_bw` (line 872, accepting app-limited samples `>= self.max_bw` at line 881 and gating `aged_bw_filter` aging on `delivered > self.smss` at line 886 while still updating `aged_bw_filter` at lines 892-896), `check_full_bw_reached` (line 1001, skipping app-limited samples in Startup at lines 1006-1011), `raise_bw_delay` (line 2082, raising in `Startup` and `ProbeBw(Up)`), `on_probe_filled` (line 2295, marking probe duplicates app-limited in Startup so they never end Startup), and `metrics` (line 2523, reporting `min(max_bw, aged_bw(), bw_shortterm, bw_delay)` at lines 2529-2536).
- `rs/kuic/src/tests/probe.rs`: `OVERHEAD` = `0.10` (line 40), `RISE` = `5 s` (line 46), `rises_to_target` (line 831), and `simulcast_reopens_top_rung` (line 1567, `#[ignore = "nightly: just rs quic-sim"]`).
- [#13187](https://github.com/moq-dev/moq/pull/13187) activates its 32 KiB `BURST_ALLOWANCE` sustained-delivery check only after Startup ends, leaving four cases that still inflate:
  1. **Light sender from byte 0 (Startup)**: 208 kbps link, 1500 B burst, 0 ms delay, 66 kbps media reads 58.6 Mbps for the whole 30 s run because Startup measures the handshake burst and stays in Startup while app-limited.
  2. **Buckets deeper than 32 KiB**: 64 KiB burst on a 200 kbps / 20 ms link reaches 3.7 Mbps.
  3. **Link drop to a bucket near the allowance**: 1 Mbps falling to a 200 kbps / 24 KiB bucket at 40 ms stays over 1.25x the link 37% of the time because a run starting from a low estimate counts the burst in its mean.
  4. **Busy-phase carryover**: 5 Mbps / 32 KiB / 20 ms carries 7,073 kbps from the busy phase into the light phase.

Already-rejected approaches measured in [#13187](https://github.com/moq-dev/moq/pull/13187) (do not repeat):
- Applying the post-Startup sustained-delivery check directly in Startup: raised `rises_to_target` probe overhead from 0.053 to 0.09-0.13 against its `0.10` budget.
- Raising the fixed allowance to 48 or 64 KiB: covered deeper buckets but missed `simulcast_reopens_top_rung`'s 5 s `RISE` budget.
- Subtracting the allowance from the run's mean: fixed the post-drop 24 KiB bucket case but pushed `Watch` recovery past 5 s in 24 of 64 seeds.

Implementation steps:
- Replace the fixed 32 KiB `BURST_ALLOWANCE` in `rs/kongest/src/bbr3/mod.rs` with a learned per-path burst depth starting at 32 KiB, growing when a reported raise collapses back once the bucket drains, and resetting on path change (bounding the learned depth so hostile peer ACKs cannot push it unboundedly).
- Allow a brief single-probe overshoot only while learning a bucket deeper than 32 KiB; never allow overshoot on buckets <=32 KiB.
- Handle Startup burst rejection without triggering extra duplicate probe rounds that push `rises_to_target` past `OVERHEAD` (0.10), and handle post-drop and 5 Mbps / 32 KiB / 20 ms carryover without pushing `Watch` or `Ladder` recovery past `RISE` (5 s).
- Coordinate with [Recover KBR bandwidth promptly after a link collapse heals](/quest/0.22.0/kbr-heal-probe-up.md) (`#13140`), which pushes in the opposite direction (fast raises after a collapsed link heals): learned burst depth and Startup gating must not stall post-collapse heal recovery.
- If any individual case cannot meet every existing budget (`OVERHEAD` 0.10, `RISE` 5 s), land the cases that pass all budgets and report or escalate the remaining tradeoff back to the maintainer rather than holding the whole quest.

Verification:
- Deterministic `kongest` unit tests in `rs/kongest/src/bbr3/` covering learned depth growth on collapse, path-change reset, Startup light-sender burst rejection, >32 KiB learning (brief single-probe overshoot only, never <=32 KiB), and post-drop carryover.
- `rs/kuic/src/tests/probe.rs` rows swept over burst depth and RTT covering all three cases from [#13255](https://github.com/moq-dev/moq/issues/13255), the 5 Mbps / 32 KiB / 20 ms carryover case, and the 64 KiB / 200 kbps / 20 ms case.
- Release-mode nightly acceptance suite (`just rs quic-sim`) plus 64 fresh seeds for `Watch` and `Ladder` (`simulcast_reopens_top_rung`), confirming all existing budgets hold.
- Regression tests from [#13187](https://github.com/moq-dev/moq/pull/13187) and from [Recover KBR bandwidth promptly after a link collapse heals](/quest/0.22.0/kbr-heal-probe-up.md) (if already landed).
- Kani proofs in `rs/kongest/src/bbr3/proofs.rs`.
- `just bench-cc` (if `bench/cc-sim` is affected).
- `nix develop --command just bench-kuic count` against the merge-base per `rs/kuic/AGENTS.md`, pasting the table and explaining any instruction-count changes in PR `## Validation`.

Public API: none. Wire: none.

## Required

- [Reject token-bucket burst inflation in BBR3 bandwidth estimates](/quest/0.22.0/bbr3-probe-burst-estimate.md) - introduces the sustained-delivery check and 32 KiB `BURST_ALLOWANCE` in `kongest` and `kuic` ([moq-dev/moq#13187](https://github.com/moq-dev/moq/pull/13187))

## Closes

- [#13255](https://github.com/moq-dev/moq/issues/13255)

## Related

- [Recover KBR bandwidth promptly after a link collapse heals](/quest/0.22.0/kbr-heal-probe-up.md) - opposite pressure (fast post-collapse raises for [#13140](https://github.com/moq-dev/moq/issues/13140)); each must run the other's regression tests
- [Search only original packets for a bandwidth probe source](/quest/0.22.x/oss-scan/kuic-bandwidth-probe.md) - bandwidth probe source selection in `rs/kuic/src/connection/bandwidth_probe.rs`
- [Replace kuic set_probe_target 0 sentinel with an optional rate](/quest/0.23/kuic-probe-target-option.md) - probe target API cleanup in `kuic`
