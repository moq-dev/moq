# [S] Check and bound clock drift in long-running semantic SRT export

## Goal

Verify with a simulated slow publisher clock whether long-running semantic SRT export accumulates enough timestamp lag to trigger SRT TSBPD sender expiry, and if confirmed, bound slow-clock drift without breaking B-frame reordering, startup pacing, or other `moq_mux::Pacer` callers' contracts.

Non-goals: changing SRT passthrough release-clock behavior (settled in [moq-dev/moq#11905](https://github.com/moq-dev/moq/pull/11905)), changing public API or wire formats, or masking drift by inflating SRT latency.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12058](https://github.com/moq-dev/moq/issues/12058) (identified during review of [moq-dev/moq#11905](https://github.com/moq-dev/moq/pull/11905)).

Context: in default semantic remuxing mode, `rs/moq-srt/src/server.rs` (`Egress`, line 110) uses a default zero-lead `moq_mux::Pacer`. In `rs/moq-mux/src/pace.rs:149`, `Pacer::absorb` computes `behind.min(self.lead.saturating_sub(self.slack))`, which clamps the shift to `0` whenever `lead == 0`. When a publisher's media clock runs slightly slow relative to wall clock (e.g. 25 ppm over 12 hours -> ~1.08 s behind), the fixed anchor maps frames progressively further into the past.

Approach:

1. **Simulate and confirm**: build a deterministic mocked-clock test driving a slow publisher clock (e.g. 25 ppm over many simulated hours) through the semantic MPEG-TS muxer and `moq-srt` `Egress` / SRT sender path. Measure whether the resulting `send_at` lag triggers SRT TSBPD sender expiry (if confirmed non-expiring end-to-end with proof, keep the regression test and close without adding unnecessary machinery).
2. **Choose the right layer if confirmed**: compare adding bounded slow-drift tracking in `moq-srt`'s `Egress` vs `moq_mux::Pacer`, checking every other caller of `moq_mux::Pacer` so no caller's fixed-anchor or `slack()` contract regresses.
3. **Preserve reordering and startup**: ensure B-frame decode-vs-presentation reordering, tune-in bursts, discontinuity re-anchoring (`hurry`), and the `clamp_to_floor` startup invariant remain intact, and verify the new slow-drift test fails without the fix and passes with it.

Public API: none. Wire: none.

## Closes

- [#12058](https://github.com/moq-dev/moq/issues/12058)
