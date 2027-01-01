# [M] Stop KBR random-loss bandwidth death spiral on live media

## Goal

Prevent `kongest` KBR (`rs/kongest/src/bbr3/mod.rs`) plus live-media rate
control (`rs/moq-mux/src/rate.rs`) from ratcheting bandwidth monotonically
downward under non-queueing random packet loss (such as 5% lossy Wi-Fi where
`rtt ≈ min_rtt`), after investigating how Chromium's QUIC congestion control
sustains 2.4–3.3 Mbps on the same link, without regressing Reno/CUBIC
coexistence or shallow-buffer safety in `rs/kongest` tests and `bench/cc-sim`.

Non-goals: relaxing `AGENTS.md`'s bufferbloat rule for general network
impairment testing (bufferbloat remains the primary impairment model; this
quest specifically fixes the real lossy-Wi-Fi `rtt ≈ min_rtt` KBR + encoder
feedback spiral); fixing KBR's lossless bulk capacity-drop tail (tracked in
[kongest-kbr-bulk-drop-tail.md](/quest/0.24/kongest-kbr-bulk-drop-tail.md));
rejecting 0 ms RTT token-bucket probe burst inflation (tracked in
[bbr3-probe-burst-estimate.md](/quest/0.24/bbr3-probe-burst-estimate.md)); or
changing public APIs or wire formats.

## Plan

Imported 2027-01-01 from
[moq-dev/moq#15153](https://github.com/moq-dev/moq/issues/15153).

Decided 2027-01-01 (maintainer, `/quest-import` of `#15153`): ✅ plan `[M]` in
`0.22.0` (prioritized ahead of `0.23`) to investigate Chromium's QUIC CC under
5% non-queueing loss and fix the KBR + live-media feedback death spiral while
keeping shallow-buffer safety and CUBIC/Reno coexistence intact (rejected:
deferring to `0.24` beside `kongest-kbr-bulk-drop-tail.md`; blindly raising
`LOSS_THRESH` without disambiguating queueing vs non-queueing loss).

### Verified root causes on `origin/main`

- **Unconditional short-term loss cut outside probing**:
  `update_congestion_signals` (`rs/kongest/src/bbr3/mod.rs:858-866`) calls
  `adapt_lower_bounds_from_congestion` -> `init_lower_bounds` ->
  `loss_lower_bounds` (`:936-967`) on *any* `loss_in_round` outside probing
  (`ProbeBw(Down | Cruise)`), cutting
  `bw_shortterm = max(bw_latest, 0.7 * bw_shortterm)` and
  `inflight_shortterm` with `BETA = 0.7` (`:85-87`) and no `LOSS_THRESH`
  (`0.02`, `:81-83`) gate.
- **Encoder feedback death spiral**:
  `Bbr3::metrics` (`rs/kongest/src/bbr3/mod.rs:2566-2588`) exposes
  `min(max_bw, aged_bw(), bw_shortterm, bw_delay)` to `moq_mux::rate::Control`
  (`rs/moq-mux/src/rate.rs:238-295`, immediate drop at `:289-291`). Any
  short-term cut immediately lowers the encoder target bitrate, which lowers
  `bw_latest` on the next round and leaves the sender app-limited;
  `update_max_bw` (`rs/kongest/src/bbr3/mod.rs:886-912`) then ages
  `aged_bw_filter` downward on starved app-limited rounds in a monotonic
  collapse (`2405 -> 2248 -> 1607 -> 1022 -> 524 -> 301 -> 240 kbps` on
  `lossy-wifi` while RTT stays flat at `120–122 ms`).
- **Duplicate-probe suppression via `probe_rtt_congested` after any loss**:
  `probe_inflight` (`rs/kongest/src/bbr3/mod.rs:2041-2047`) returns `None`
  whenever `self.probe_rtt_congested.is_some()`. Every single lost packet sets
  `probe_rtt_congested = Some(Duration::from_secs(u64::MAX))` via `note_loss`
  -> `start_congestion_round` (`:1825-1842`, line `:1840`), and outside a
  spurious-loss undo it clears only when `set_min_rtt_stamp` (`:1431`) restarts
  the 10 s `min_rtt` filter. At even 0.5% random loss (~100 packets/s, roughly
  one lost packet every 2 s, as seen on `3g/receiver/1` in
  [#15156](https://github.com/moq-dev/moq/issues/15156)), `probe_rtt_congested`
  stays set almost continuously and blocks duplicate probes from lifting an
  app-limited encoder. Note that [#12179](https://github.com/moq-dev/moq/pull/12179)
  (`cf74673ff7`) added `probe_rtt_congested` intentionally to stop probing into
  a competing CUBIC flow's full queue, so any change here must preserve
  competing-flow protection.
- **Immediate `ProbeBw(Up)` exit under 5% random loss**:
  Even when probing does run and `ProbeBw(Refill -> Up)` resets `bw_shortterm`,
  `process_lost_packet` (`rs/kongest/src/bbr3/mod.rs:1800-1815`) evaluates
  `inflight_too_high` (`lost > 0.02 * tx_in_flight`, `:1903-1944`). Under 5%
  random loss, `handle_inflight_too_high` (`:1926-1942`) immediately exits
  `ProbeBw(Up)` via `start_probe_bw_down` (`:1937-1940`) and, on non-app-limited
  samples (`:1928-1934`), caps `inflight_longterm` (for app-limited samples
  `inflight_longterm` is skipped, leaving `probe_rtt_congested` and early
  `ProbeBw(Up)` exit as the recovery blockers).

### Investigation and design

1. **Compare Chromium QUIC CC against `kongest` KBR/BBR3**:
   - Inspect how Chromium's QUIC congestion control (BBRv2/BBRv3 / CUBIC
     fallback and `GetBandwidthEstimate` / pacing / loss-bound exposure)
     sustains 2.4–3.3 Mbps on `livetok-parity/lossy-wifi` (8 Mbps, 120 ms RTT,
     5% uniform random loss, 100 ms queue) without collapsing.
   - Reproduce the monotonic collapse deterministically in `rs/kongest` across
     a matrix of random loss rates (`0%`, `0.5%`, `1%`, `5%`, `10%`), queueing
     vs non-queueing paths, and bulk vs app-limited live-media feedback loops
     (including an encoder following `metrics()`).
2. **Design and implement the fix in `rs/kongest/src/bbr3/mod.rs`**:
   - Evaluate and pick the cleanest long-term mechanism addressing all four
     causes above:
     - delay-gated loss disambiguation when `rtt ≈ min_rtt` (distinguishing
       non-queueing random loss from congestion loss with a standing queue,
       while still honoring real shallow drop-tail / AQM congestion and
       protecting `ce_in_round` ECN signals),
     - gating `Bbr3::metrics` exposure of transient `bw_shortterm` vs
       `LOSS_THRESH` gating on `adapt_lower_bounds_from_congestion`, and
     - `probe_rtt_congested` / `ProbeBw(Up)` recovery adjustments so 0.5%–5%
       non-queueing loss does not permanently suppress duplicate probes on
       app-limited media flows while strictly preserving `#12179`'s protection
       against probing into a competing CUBIC flow's standing queue.
   - Keep Reno/CUBIC coexistence, shallow drop-tail / AQM safety, ECN (`CE`),
     and KBR's RTT step-down guards intact; do not simply raise `LOSS_THRESH`
     blindly.
   - Note explicitly that `AGENTS.md`'s bufferbloat rule remains unchanged for
     general network impairment testing; random-loss tests added here stay
     scoped to this KBR non-queueing-loss invariant.

### Verification

- **Formal proofs (`rs/kongest/src/bbr3/proofs.rs`)**: keep existing Kani
  proofs passing and extend/add a Kani harness proving the new lower-bound /
  loss-disambiguation invariants (e.g., `cwnd >= min_pipe_cwnd`, positive
  finite `pacing_rate`, bounded state transitions across loss/CE/probe states).
- **CI-gated deterministic regression tests (`rs/kongest/src/bbr3/test.rs`)**:
  - Put all required CI regression tests in `rs/kongest` (`bench/cc-sim` is
    on-demand only and never runs in CI), with negative controls failing without
    the fix:
    - 5% random non-queueing loss (`rtt ≈ min_rtt`) with an app-limited media
      rate-follower proving bandwidth does not monotonically death-spiral,
    - 0.5% random loss proving `probe_rtt_congested` does not permanently
      suppress duplicate probes on an app-limited flow, and
    - real congestion loss (shallow drop-tail buffer and competing CUBIC/Reno
      flows) proving KBR still backs off, honors `#12179`'s competing-flow
      probe hold, and coexists safely.
- **On-demand scorecard and instruction counts**:
  - Run `just bench-cc` to confirm no regressions across drop-tail, bufferbloat,
    step-down, and CUBIC/Reno coexistence scenarios. If adding a random-loss
    row to `bench/cc-sim`, also update `bench/cc-sim/README.md:3, 27` and
    `bench/cc-sim/src/sim.rs:4-5` (which currently state `loss` stays 0
    everywhere).
  - Run `nix develop --command just bench-kuic count` on an `x86_64` Linux host
    per `rs/kuic/AGENTS.md` (since `kuic` runs `kongest` per packet), pasting
    and attributing the table in `## Validation`.
  - Run `just rs fast kongest` and `just ci`.

Public API: none. Wire: none.

## Hosts

- linux - `just bench-cc` and `just bench-kuic count` run on Linux
- x86_64 - `nix develop --command just bench-kuic count` requires x86-64 Linux per `rs/kuic/AGENTS.md`

## Closes

- [#15153](https://github.com/moq-dev/moq/issues/15153)

## Related

- [Tighten KBR's worst-case lossless capacity-drop tail on bulk flows](/quest/0.24/kongest-kbr-bulk-drop-tail.md) - sibling `rs/kongest` KBR step-down tail quest
- [Reject token-bucket burst inflation in BBR3 bandwidth estimates](/quest/0.24/bbr3-probe-burst-estimate.md) - sibling `rs/kongest` BBR3 bandwidth estimation quest
- [Add exponential backoff for aborted ABR upgrades and rapid down-switches](/quest/0.22.0/watch-abr-upgrade-backoff.md) - sibling quest imported from [#15156](https://github.com/moq-dev/moq/issues/15156) (which also observed 0.5% loss suppressing probing on `3g/receiver/1`)
