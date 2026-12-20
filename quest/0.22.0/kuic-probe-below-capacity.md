# [M] Lift kuic bandwidth probe to PROBE target when path capacity exceeds it

## Goal

`kuic`'s bandwidth probe lifts BBR3's delivery-rate estimate to at least the `PROBE` target within `RISE` (5 s) whenever path capacity exceeds the target, keeping the `Viewers` claim-equals-threshold contract intact. Non-goals: relaxing switch-up thresholds in native or browser players, or changing public APIs or wire formats.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12633](https://github.com/moq-dev/moq/issues/12633)): ✅ fix in `kuic` keeping the `Viewers` claim-equals-threshold contract intact (rejected: relaxing switch-up thresholds in players).

Background: in `rs/moq-watch`'s shaped receiver-leg test ([moq-dev/moq#12632](https://github.com/moq-dev/moq/pull/12632), `just rs watch-shaped`), a 4 Mbit/s downlink narrowed to 400 kbit/s and widened back to 4 Mbit/s (500 ms queue) with a 1.25 Mbit/s `PROBE` target while 250 kbit/s `sd` plays at 30 fps settles at 1.13–1.23 Mbit/s and waits 77–193 s on noise to touch 1.25 Mbit/s. Existing `kuic` tests already pass when capacity exceeds target on simpler profiles: `sparse_rises_to_target` (`rs/kuic/src/tests/probe.rs:892`: 250 kbit/s constant media, 1.25 Mbit/s target, 2 Mbit/s path, 40 ms RTT, no congestion drop) and `rises_to_target` (12 Mbit/s path, 4 Mbit/s target) both reach target within `RISE`, while `simulcast_reopens_top_rung` drops and reopens to a path equal to the target.

- Measure and diagnose why `rs/kuic/src/connection/bandwidth_probe.rs` plateaus short of `target` in the shaped-watch scenario when `sparse_rises_to_target` and `rises_to_target` pass: focus on what differs from those passing tests (the narrow-then-widen congestion sequence, 30 fps frame bursts and keyframes vs constant pacing, the 500 ms shaper queue/RTT, and `Bucket` pacing at `target` vs sparse duplicate supply) rather than blindly multiplying the probe rate without confirming the root cause.
- Fix the root cause in `rs/kuic` so BBR3's delivery-rate estimate reaches at least `target` within `RISE` (5 s) whenever path capacity exceeds `target`, without flooding constrained paths or regressing existing probe acceptance guards.
- Add a `kuic` guard test in `rs/kuic/src/tests/probe.rs` capturing the failing shape (narrow-then-widen with capacity above `target`, 30 fps bursty media/keyframes, and matching queue/RTT) and verify it fails on the unfixed probe and passes within `RISE` after the fix.
- Once [moq-dev/moq#12632](https://github.com/moq-dev/moq/pull/12632) lands, restore the widening `hd, sd, hd` assertion in `rs/moq-watch/src/player/test/shaped.rs` if it is still relaxed.

Public API: none. Wire: none.

## Closes

- [#12633](https://github.com/moq-dev/moq/issues/12633)

## Related

- [Extract reusable rs/moq-watch synced player crate](/quest/0.22.x/media-transport-bench/watch-crate.md) - introduces `rs/moq-watch/src/player/test/shaped.rs` (open PR [moq-dev/moq#12632](https://github.com/moq-dev/moq/pull/12632))
- [Probe](/quest/parked/probe/README.md) - bandwidth probing design
