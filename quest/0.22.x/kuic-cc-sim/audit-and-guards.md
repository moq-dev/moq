# [M] Step KBR down within a round of a lossless capacity drop

## Goal

After a lossless capacity drop behind a bufferbloated queue, KBR's bandwidth estimate (and so the PROBE estimate `@moq/watch` steps down on) follows the drop within about a round trip of the queue building, rather than after two rounds that each stretch with the queue they measure. Audio should then stop stalling behind queued video. It must not cut falsely under transient jitter, beside a loss-based (CUBIC) flow, or on a propagation-RTT change, and it must rely only on signals Chrome provides (Chrome negotiates no QUIC `receive-ts`).

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`): ✅ fix uncovered CC bugs in `kuic`/`kongest` without blocking `0.22.0` (rejected: gating `0.22.0`); ✅ keep Nightly CI free of external QUIC crates, with `kuic`-internal guards in `rs/kuic/src/tests/probe.rs` while `bench/cc-sim/` stays on demand (rejected: running `bench/cc-sim/` in Nightly; dropping it).

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11016](https://github.com/moq-dev/moq/issues/11016)): ✅ fold #11016 into this quest (rejected: a standalone quest; closing under the `#7952` deferral).

[moq-dev/moq#12342](https://github.com/moq-dev/moq/pull/12342) landed the audit, the ProbeBW_DOWN drain fix, and both Nightly guards (`borderline_skips_probe_rtt`, `simulcast_reopens_top_rung`), and measured what remains on `8edb789dcf`:

- `bench/cc-sim`'s simulcast, alone: KBR picks a rung the 500 kbit/s path carries 2.4 s after the drop. In seed 1, its first watching round closes 0.85 s after the drop, and the second closes at 2.4 s, because it waits out the queue the first round built. Then KBR cuts `bw_delay` (`rs/kongest/src/bbr3/mod.rs`, `step_down_round`, `STEP_DOWN_ROUNDS`).
- Browser A/V row (`just test audio-quality --av --profiles av-bloat --codecs opus`, 4 Mbit/s to 450 kbit/s behind a 1 s queue): the player stepped down 4.8 s after the drop, against 8-12 s before KBR, with about 1 s a minute of audio trimmed.

Hold any change to `bench/cc-sim`'s simulcast and capacity-step rows, its coexistence and control rows (no lost share or extra ProbeRTT beside CUBIC), kongest's `rtt_step_down_*` tests (including `rtt_step_down_ignores_low_rtt_jitter`), and the Nightly `tests::probe::simulcast_reopens_top_rung` guard. Re-run the A/V row before and after, and refresh `bench/cc-sim/README.md`'s Audit entry.

Public API: none. Wire: none.

## Closes

- [#11016](https://github.com/moq-dev/moq/issues/11016)
