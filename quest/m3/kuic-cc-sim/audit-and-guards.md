# [M] Fix uncovered kuic CC bugs and add Nightly app-limited A/B guards

## Goal

Every congestion-control bug or unexpected regression that `bench/cc-sim/` uncovers in `kuic`/`kongest` relative to `moq-noq-proto`, `quinn-proto`, and Cloudflare `quiche` is triaged and fixed (with updated before/after metrics in `bench/cc-sim/README.md`), and fast zero-external-dep A/B guards in `rs/kuic/src/tests/probe.rs` protect the `ProbeRTT`-skip and simulcast-probing wins in Nightly `just rs quic-sim`.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):
- ✅ Fix uncovered CC bugs in `kuic`/`kongest` without blocking `0.22.0` (`m3`, shipping in `0.22.x` if `0.22.0` cuts first) (rejected: gating `0.22.0`).
- ✅ Keep Nightly CI free of external QUIC crates by adding fast `kuic`-internal A/B guards in `rs/kuic/src/tests/probe.rs` while `bench/cc-sim/` stays on-demand (rejected: running `bench/cc-sim/` in Nightly; dropping `bench/cc-sim/`).

Implementation guidance:
- **Triage and fixes**:
  - Review the `bench/cc-sim/README.md` tables across bulk bufferbloat, app-limited live media, and simulcast recovery, plus the five previously unmeasured BBR3 tuning choices recorded in `rs/kuic/README.md` (`ProbeBW_UP`/`DOWN` end, min loss events per round, initial window, receive-timestamp clamping, CE ratio) where the scorecard exposes a real gap.
  - Fix verified non-breaking `kuic`/`kongest` CC bugs inline with targeted unit and simulation regression tests. If any finding requires a public API or wire change, or a large redesign, file a tracked issue instead of smuggling breaking changes into this quest.
  - Re-run `just bench-cc` after fixes and update `bench/cc-sim/README.md` with before/after tables and explicit notes for any remaining deliberate trade-offs.
- **Nightly `kuic`-internal A/B guards** (`rs/kuic/src/tests/probe.rs`, run by Nightly `just rs quic-sim`, using `kongest/lab` which `rs/kuic` already enables in `[dev-dependencies]`):
  - **`ProbeRTT`-skip A/B guard**: run the 60 s borderline keyframed live stream (0% random loss, bufferbloated FIFO queue) under `kuic` BBR3 with `ProbeRTT` skip enabled vs disabled (`lab` toggle). Assert skip-enabled keeps every frame within the 400 ms playout deadline while skip-disabled breaches it during `ProbeRTT`, and assert skip-enabled still enters `ProbeRTT` on a genuinely congested shared queue.
  - **Simulcast-ladder recovery A/B guard**: run a multi-rung simulcast ladder over a zero-loss bufferbloated step-down/step-up bottleneck (`4 Mbps -> 500 kbps -> 4 Mbps`) with probing enabled vs disabled, asserting probing climbs back to the top rung within budget while no-probing remains stuck on the low rung.

Public API: none. Wire: none.

## Required

- [Build deterministic cross-stack bufferbloat CC simulator in bench/cc-sim](/quest/m3/kuic-cc-sim/harness.md) - produces the initial cross-stack scorecard and `lab` ablation toggles this quest audits and guards against
