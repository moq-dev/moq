# [M] Investigate KBR path_min_rtt re-anchoring after a persistent propagation RTT rise

## Goal

Investigate whether positive in-band evidence safely lets `kongest` KBR re-anchor `path_min_rtt` after a persistent same-path propagation RTT rise (restoring [#15187](https://github.com/moq-dev/moq/pull/15187)'s `app_limited_loss` probe recovery on low-delay Wi-Fi radio loss) without regressing `sharing_across_min_rtt_resets`, shallow-buffer drop-tail protection, or CE handling. Implement, test, and prove the classifier in Kani if safe; otherwise document the concrete competing-queue counterexample showing why no in-band classifier safely separates a persistent propagation RTT rise from a standing competitor queue, and keep the conservative monotonic floor with boundary tests.

Non-goals: relaxing `AGENTS.md`'s bufferbloat impairment rule (keep any random-loss test narrowly scoped to [#15153](https://github.com/moq-dev/moq/issues/15153)'s Wi-Fi radio-loss carve-out); resetting `path_min_rtt` on every 10 s BBR `min_rtt` filter expiry; making real-session reroute frequency claims beyond simulation evidence; changing public `kongest` API or wire formats.

## Plan

Imported 2027-01-01 from [#15226](https://github.com/moq-dev/moq/issues/15226) (follow-up to merged [#15187](https://github.com/moq-dev/moq/pull/15187) at `e9fcec8482`, closing [#15153](https://github.com/moq-dev/moq/issues/15153); simulator baseline measured at `7351142814`).

Settled 2027-01-01: plan `[M]` in `quest/0.24/` beside [kongest-kbr-sparse-first-packet-loss.md](/quest/0.24/kongest-kbr-sparse-first-packet-loss.md), [kongest-kbr-bulk-drop-tail.md](/quest/0.24/kongest-kbr-bulk-drop-tail.md), and [bbr3-probe-burst-estimate.md](/quest/0.24/bbr3-probe-burst-estimate.md), explicitly allowing either a Kani-proven positive-evidence re-anchor rule or a documented competing-queue counterexample keeping the conservative monotonic floor (rejected: resetting `path_min_rtt` on every 10 s BBR `min_rtt` filter expiry).

### Verified baseline on `main`

- `rs/kongest/src/bbr3/mod.rs:125` (`SIMILAR_MIN_RTT = 1.125`) and `:592` (`RttStepDown::path_min_rtt: Option<Duration>`): retains the lowest nonzero RTT seen on the path even across 10 s BBR `min_rtt` filter resets (`min_rtt_stamp` at `:434, 1421-1452, 1617`).
- `rs/kongest/src/bbr3/mod.rs:2247-2295` (`Bbr3::update_rtt_step_down`, specifically `:2263`): updates `detector.path_min_rtt` monotonically (`m.min(rs.rtt)`), never raising it on the same path.
- `rs/kongest/src/bbr3/mod.rs:1829-1881` (`Bbr3::app_limited_loss`, specifically `:1855-1870`): computes `clear = floor.as_secs_f64() * SIMILAR_MIN_RTT` from `path.path_min_rtt`. When propagation RTT rises persistently from 40 ms to 50 ms on the same path (above `40 * 1.125 = 45 ms`), `app_limited_loss` returns `false`, so `process_lost_packet` (`:1889-1915`) falls back to `note_loss()` -> `start_congestion_round()` (`:1921-1944`) and holds duplicate probes on radio loss.
- `rs/kongest/src/bbr3/proofs.rs:45-149` (`media_loss` Kani harness): models `path.path_min_rtt` via `inflated_min` (`:99-103`) and proves that an inflated `min_rtt` above `path_min_rtt` cannot discount losses.
- `rs/kongest/src/bbr3/test.rs`:
  - `:339-373` (`follows_an_rtt_step`, `kbr_lifts_a_cut_that_drains_nothing`): bulk RTT-step behavior and KBR cut-lifting when a cut drains nothing.
  - `:937-1029` (`wifi_loss_does_not_starve_a_rate_follower`): `#15153` Wi-Fi radio-loss rate-follower suite.
  - `:1082-1166` (`shallow_losses_still_limit_media`, `startup_drains_a_shallow_queue`, `shallow_drop_below_the_media_rate`) and `:1227-1285` (`sharing_with_loss_based_uploads`): shallow-buffer drop-tail and rival-queue tests.
  - `:1288-1314` (`sharing_across_min_rtt_resets`): 8 staggered CUBIC uploads across five 10 s `min_rtt` filter windows (`<= 30` probe opportunities on `main`; resetting `path_min_rtt` on every 10 s filter expiry allowed `114`).

### Key technical crux

Cutting *our own* inflight also fails to drain 8 competing CUBIC uploads' standing queue (`sharing_across_min_rtt_resets`), so "my own cut drained nothing" does not distinguish a persistent propagation RTT increase from a standing competitor queue. Any candidate re-anchor rule must use positive in-band evidence (for example, sustained low-jitter ACK timing over a bounded window with hysteresis, absence of CE and congestion/flight loss, and route/address continuity) and withstand adversarial multi-flow standing queues, shallow FIFOs, and delayed ACKs.

### Investigation, implementation, and verification steps

1. **Reproduce `#15226` in `rs/kongest/src/sim.rs`:**
   - Wire the `#15226` scenario from the `Live` case of `wifi_loss_does_not_starve_a_rate_follower` (`rs/kongest/src/bbr3/test.rs:937-1029`): immediate ACKs, 80% grant, 3 Mbit/s cap, 8 Mbit/s link, 100 ms FIFO; start at 40 ms RTT for 10 s with lossless `MEDIA`, then step the link to 50 ms RTT and enable 5% random loss and the rate follower.
   - Compare seeds 1–20 against a constant 50 ms RTT control (baseline averaged 1.56 Mbit/s original media in the final 9.9 s with 18/20 seeds below 2.4 Mbit/s, vs 2.66 Mbit/s control with 1/20 below 2.4 Mbit/s). Keep simulator findings explicitly separate from real-session reroute frequency claims.
2. **Evaluate positive-evidence re-anchoring against adversarial queues:**
   - Test candidate re-anchor criteria against:
     - `sharing_across_min_rtt_resets` (8 staggered CUBIC uploads across five 10 s windows, keeping probe opportunities `<= 30`),
     - `sharing_with_loss_based_uploads` and `#12179`'s competing-flow hold,
     - `shallow_losses_still_limit_media`, `startup_drains_a_shallow_queue`, and `shallow_drop_below_the_media_rate`,
     - `follows_an_rtt_step` and `kbr_lifts_a_cut_that_drains_nothing`,
     - ECN CE marks, gradual vs abrupt RTT steps, address migration, and timer/ACK loss.
   - **If a safe classifier exists:** implement it in `rs/kongest/src/bbr3/mod.rs` and extend `rs/kongest/src/bbr3/proofs.rs` (`media_loss` and any path-floor transition invariant) so Kani proves that competing queues, CE marks, persistent congestion, and shallow-FIFO drops cannot trigger premature re-anchoring or discount congestion losses.
   - **If no in-band classifier safely separates a same-path propagation RTT rise from a standing competitor queue:** keep the conservative monotonic `path_min_rtt` floor, document the concrete competing-queue counterexample in code comments and PR `## Validation`, and keep regression tests locking in the conservative boundary.
3. **Verification:**
   - Add deterministic seeded `kongest` tests (keeping random-loss tests narrowly scoped to `#15153`'s Wi-Fi radio-loss carve-out per `AGENTS.md`) covering 40 -> 50 ms abrupt and gradual RTT rises vs constant-RTT controls, address migration, timer/ACK loss, CE handling, shallow-buffer drops, and competing uploads.
   - Run Kani proofs (`rs/kongest/src/bbr3/proofs.rs`), `just rs fast kongest`, `just bench-cc`, `nix develop --command just bench-kuic count` (per `rs/kuic/AGENTS.md` if `rs/kongest/src/` changes), and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15226](https://github.com/moq-dev/moq/issues/15226)

## Related

- [Investigate KBR probe recovery after sparse first-packet-after-idle loss](/quest/0.24/kongest-kbr-sparse-first-packet-loss.md) - sibling `0.24` `rs/kongest` KBR `app_limited_loss` follow-up to `#15187`
- [Tighten KBR's worst-case lossless capacity-drop tail on bulk flows](/quest/0.24/kongest-kbr-bulk-drop-tail.md) - sibling `0.24` `rs/kongest` KBR congestion-control quest
- [Reject token-bucket burst inflation in BBR3 bandwidth estimates](/quest/0.24/bbr3-probe-burst-estimate.md) - sibling `0.24` `rs/kongest` BBR3/KBR probing quest
- [Extract kuic stack into moq-dev/kuic (renamed from moq-dev/web-transport)](/quest/0.24/extract-kuic-repo/README.md) - Step 3 migrates this quest to `moq-dev/kuic` if extraction lands first
