# [M] Tighten KBR's worst-case lossless capacity-drop tail on bulk flows

## Goal

Eliminate KBR's up-to-11 s tail when detecting a lossless capacity drop on a bulk flow without receive timestamps (`rs/kongest/src/bbr3/mod.rs`), tightening `kbr_follows_a_capacity_drop`'s worst-case phase bounds (`rs/kongest/src/bbr3/test.rs:295-298`) across the full probe cycle without regressing RTT-step handling, competing-CUBIC stand-down, or `bench/cc-sim` scenarios.

Non-goals: correcting `Config::kbr`'s existing `"within about 2 s"` doc comment (handled separately now); adding receive-timestamp wire dependencies; public API or wire changes.

## Plan

Decided 2026-12-25 (maintainer): ✅ plan fixing KBR's up-to-11 s bulk capacity-drop tail in `0.24` beside [bbr3-probe-burst-estimate.md](/quest/0.24/bbr3-probe-burst-estimate.md), while correcting the `"about 2 s"` doc claim in `rs/kongest/src/bbr3/mod.rs:2658` separately now (rejected: accepting the 11 s bulk tail and closing [#13929](https://github.com/moq-dev/moq/issues/13929)).

### Verified baseline

- In `rs/kongest/src/sim.rs` (10 Mbit/s, 40 ms RTT, 20 s buffer, 80 drop instants spread over 8 s), KBR (`Config::kbr` at `rs/kongest/src/bbr3/mod.rs:2653-2664`, `update_rtt_step_down` / `step_down_round` at `:2129-2171`) currently shows:
  - 1/2 drop: median 0.37 s, max 1.07 s
  - 1/4 drop: median 0.65 s, p90 2.7 s, max 6.5 s
  - 1/10 drop: median 2.8 s, p90 8.5 s, max ~11 s (about a quarter of 1/10 drops wait 8 to 12 s while the queue grows)
- `kbr_follows_a_capacity_drop` (`rs/kongest/src/bbr3/test.rs:295-298`) currently permits up to `secs(7)` worst-case on a 1/4 drop and `secs(12)` worst-case on a 1/10 drop.

### Implementation and verification

1. **Diagnose phase-dependent detection delay**:
   - Instrument `update_rtt_step_down` and `step_down_round` (`rs/kongest/src/bbr3/mod.rs:2129-2171`) across the 80 drop instants in `rs/kongest/src/sim.rs` to identify which BBR3 probe-cycle phases delay RTT step-down detection on 1/4 and 1/10 bulk drops (e.g., waiting for a probe phase boundary, baseline RTT refresh, or delivery-rate window interaction).
2. **Fix the tail without breaking competing-flow or RTT-step guards**:
   - Update KBR's step-down detection/trigger in `rs/kongest/src/bbr3/mod.rs` so lossless capacity drops across all probe-cycle phases step down and drain promptly.
   - Keep `kbr_lifts_a_cut_that_drains_nothing`, `kbr_cuts_an_app_limited_flow`, `kbr_holds_a_startup_cut`, `kbr_ignores_a_viewers_rtt_step`, and `follows_an_rtt_step` (`rs/kongest/src/bbr3/test.rs:342-490`) passing so route RTT increases and competing loss-based flows still do not trigger false cuts.
3. **Tighten tests and benchmark**:
   - Tighten the worst-case bounds in `kbr_follows_a_capacity_drop` (`rs/kongest/src/bbr3/test.rs:295-298`) and add phase-sweep coverage confirming the 1/4 and 1/10 tails stay bounded.
   - Update `Config::kbr`'s doc comment (`rs/kongest/src/bbr3/mod.rs:2653-2664`) to match the verified worst-case behavior.
   - Run `just bench-cc` (`bench/cc-sim/src/report.rs:230`, `bench/cc-sim/src/stack/kuic.rs:72-74`) to verify step-down, standing-queue, and CUBIC-coexistence scenarios, run `nix develop --command just bench-kuic count` per `rs/kuic/AGENTS.md`, keep `rs/kongest/src/bbr3/proofs.rs` Kani proofs passing, and run `just check`.

Public API: none. Wire: none.

## Closes

- [#13929](https://github.com/moq-dev/moq/issues/13929)

## Related

- [Reject token-bucket burst inflation in BBR3 bandwidth estimates](/quest/0.24/bbr3-probe-burst-estimate.md) - sibling `0.24` `rs/kongest` BBR3/KBR bandwidth estimation quest
