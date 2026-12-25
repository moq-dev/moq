# [M] Replace rs/kongest private-field white-box tests with black-box Controller Sim suite

## Goal

Cut ~13k LoC (~75% of `rs/kongest`'s 17.3k test LoC, 427 tests) by deleting `impl Deref for Driver { type Target = Bbr3; }` and the 450+ direct private-field assertions across `bbr3` and `gcc`, replacing them with one parameterized black-box `Sim` behavioral suite driving the public `Controller` trait alongside `kongest`'s existing Kani and Verus proofs.

Non-goals: weakening `rs/kongest/src/{bbr3,pacer,rate}/proofs.rs` (Kani), `rs/kongest/verify/` (Verus), `bench/cc-sim`, or changing congestion controller behavior.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ delete private-field white-box assertions in `rs/kongest` and test through the public `Controller` trait and black-box link simulator.

Approach:

1. **BBR3 (`rs/kongest/src/bbr3/mod.rs:2720-9662`, 6,943 LoC, 118 tests)**:
   - Delete `impl Deref for Driver` and `impl DerefMut for Driver` (`mod.rs:2855-2867`), which expose internal `Bbr3` fields (`state`, `max_bw`, `round_count`, `inflight_longterm`, `bdp`, `min_rtt_filter_len`, `full_bw_reached`) to 450 direct assertions.
   - Replace the internal-transition unit tests with **1 parameterized black-box `Sim` behavioral suite** driving `Controller::{on_sent, on_ack, on_loss, on_app_limited, window, pacing_rate}` across canonical link profiles (steady bottleneck, BW step-up/step-down, bufferbloat queue, lossy link, app-limited burst, RTT step, ECN CE, ACK aggregation) asserting observable metrics (utilization, queue delay bound, convergence time, no cwnd collapse).
   - Preserve `probe_up_recovers_from_a_healed_collapse` (`rs/kongest/src/bbr3/mod.rs:9197`, relied on by [bbr3-probe-burst-estimate](/quest/0.24/bbr3-probe-burst-estimate.md) to guard [moq-dev/moq#13140](https://github.com/moq-dev/moq/issues/13140)), adapting it to the black-box `Controller` API if needed while keeping its exact name and healed-collapse recovery assertion, and verify with `rg` for any other cross-referenced tests.
   - **30-day empirical `"good tests"` guardrail (KEEP invariants)**: include immediate keep-alive ACK pacing recovery (`pacing_recovers_on_an_ack_within_one_clock_tick` at `rs/kongest/src/bbr3/test/clock.rs:8`) and `rtt_step_down_drains_down_to_the_cut_rate` (caught bugs in `azure-x64` sessions) as explicit black-box `Sim` scenarios.
2. **GCC (`rs/kongest/src/gcc/loss_based_bwe_v2.rs:1394-3683` 2,290L, `probe_controller.rs:626-2077` 1,452L, `tests.rs`, `delay_based_bwe.rs`)**:
   - Apply the same black-box behavioral consolidation through GCC's public estimator/controller APIs over the same link simulator profiles.
3. **Validation**: run `just ci` (and confirm `just rs kani kongest` / `just rs verify` still pass if available), reporting before/after test LoC, test count, runtime, and coverage in `## Validation`.

Public API: none. Wire: none.
