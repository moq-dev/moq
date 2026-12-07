# [M] Fix uncovered kuic CC bugs and add Nightly app-limited A/B guards

## Goal

Every congestion-control bug or unexpected regression that `bench/cc-sim/` uncovers in `kuic`/`kongest` relative to `moq-noq-proto` and `quinn-proto` is triaged and fixed (with updated before/after metrics in `bench/cc-sim/README.md`), including the lossless bufferbloat PROBE estimate lag that causes late ABR step-down and audio stalls behind queued video, and fast zero-external-dep A/B guards in `rs/kuic/src/tests/probe.rs` protect the `ProbeRTT`-skip and simulcast-probing wins in Nightly `just rs quic-sim`.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):
- ✅ Fix uncovered CC bugs in `kuic`/`kongest` without blocking `0.22.0` (`m3`, shipping in `0.22.x` if `0.22.0` cuts first) (rejected: gating `0.22.0`).
- ✅ Keep Nightly CI free of external QUIC crates by adding fast `kuic`-internal A/B guards in `rs/kuic/src/tests/probe.rs` while `bench/cc-sim/` stays on-demand (rejected: running `bench/cc-sim/` in Nightly; dropping `bench/cc-sim/`).

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11016](https://github.com/moq-dev/moq/issues/11016)):
- ✅ Fold [moq-dev/moq#11016](https://github.com/moq-dev/moq/issues/11016) (lossless bufferbloat PROBE estimate holding the pre-drop 4 Mbit/s rate for 8-12 s so ABR steps down late and audio stalls behind queued video) into this quest (rejected: standalone `0.22.x-later` quest; closing under the 2026-11-05 `#7952` deferral).

Implementation guidance:
- **Triage and fixes**:
  - Review the `bench/cc-sim/README.md` tables across bulk bufferbloat, app-limited live media, and simulcast recovery, plus the five previously unmeasured BBR3 tuning choices recorded in `rs/kuic/README.md` (`ProbeBW_UP`/`DOWN` end, min loss events per round, initial window, receive-timestamp clamping, CE ratio) where the scorecard exposes a real gap.
  - Address the lossless bufferbloat PROBE step-down lag (`rs/kongest/src/bbr3/mod.rs:2166-2187`, where `max_bw`/`aged_bw` filters hold the pre-drop rate for 8-12 s when `bw_shortterm` and `bw_delay` are `INFINITY`, independently observed in [moq-dev/moq#11008](https://github.com/moq-dev/moq/pull/11008) and [moq-dev/moq#10977](https://github.com/moq-dev/moq/pull/10977)). Note that Chrome does not negotiate QUIC `receive-ts`, so any relay-to-browser fix must rely on signals Chrome provides (such as BBR3 RTT inflation / standing-queue delivery-rate decay, and/or `@moq/watch` ABR reacting to PROBE `rtt` inflation alongside `bitrate`), without causing false downswitches under transient jitter or TCP coexistence.
  - Fix verified non-breaking `kuic`/`kongest` CC bugs inline with targeted unit and simulation regression tests. If any finding requires a public API or wire change, or a large redesign, file a tracked issue instead of smuggling breaking changes into this quest.
  - Re-run `just bench-cc` after fixes and update `bench/cc-sim/README.md` with before/after tables and explicit notes for any remaining deliberate trade-offs.
- **Nightly `kuic`-internal guards** (`rs/kuic/src/tests/probe.rs`, marked `#[ignore = "nightly: just rs quic-sim"]` so `just rs quic-sim` runs them in release mode without adding 60 s debug loops to PR gates, enabling `kongest/_ablation` in `rs/kuic`'s `[dev-dependencies]`; pass `--success-output immediate` to the `tests::probe::` nextest invocation in `rs/justfile` so the logged ablation comparisons appear in passing Nightly runs):
  - Avoid duplicating existing coverage (`borderline_frames_meet_deadline` at `probe.rs:1349`, `congested_interval_enters_probe_rtt` at `rs/kongest/src/bbr3/mod.rs:8153`, and `compare()` / `steps_keyframes` / `steps_constant` / `queue_depths` at `probe.rs:595-1308`). Add only the two missing checks, asserting on default `kuic` and logging the ablated controls without brittlely requiring ablated runs to fail:
    1. **Borderline `ProbeRTT`-skip control**: run the 60 s keyframed borderline stream (0% random loss, bufferbloated FIFO queue) under default `kuic` BBR3 alongside a skip-disabled (`_ablation`) control, asserting default `kuic` stays under the 400 ms playout deadline and reporting the p99/max frame delay delta.
    2. **Simulcast-ladder step-down/reopen guard**: run a multi-rung simulcast ladder over a zero-loss bufferbloated step-down/step-up bottleneck (`4 Mbps -> 500 kbps -> 4 Mbps`) where the sender actually steps down to the low rung on congestion (unlike `steps_keyframes`'s constant media bitrate or `sparse_rises_to_target`'s flat link), asserting default `kuic` with probing recovers the top rung within budget while logging the no-probe baseline.

Public API: none. Wire: none.

## Required

- [Build deterministic cross-stack bufferbloat CC simulator in bench/cc-sim](/quest/m3/kuic-cc-sim/harness.md) - produces the initial cross-stack scorecard and `_ablation` toggles this quest audits and guards against

## Closes

- [#11016](https://github.com/moq-dev/moq/issues/11016)
