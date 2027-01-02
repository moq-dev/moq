# [M] Fix kongest KBR probe-fill/delay-bound bugs, moq-net Adopters headroom, and qmux/kuic credit guards

## Goal

Fix verified transport and congestion-control bugs from [#15187](https://github.com/moq-dev/moq/pull/15187), [#15192](https://github.com/moq-dev/moq/pull/15192), and [#15194](https://github.com/moq-dev/moq/pull/15194): reset `bw_probe_fill` on every `ProbeBW_REFILL` entry in `kongest` (+ Kani invariant), decouple KBR `app_limited_loss` state from `RttStepDown` so `delay_bound` activation does not disable `#15187`, rank `moq-net` `Adopters` by effective usable media budget (preserving `Allocator::set_target(Some(x))`'s documented probe-as-given contract), and harden `js/qmux` `Credit.refund()` + `kuic`'s `Sender` model for partial-transmit resets.

Non-goals: re-anchoring `kongest`'s monotonic `path_min_rtt` after persistent propagation RTT rises (tracked in [kongest-kbr-propagation-rtt-rise.md](/quest/0.24/kongest-kbr-propagation-rtt-rise.md)); sparse first-packet-after-idle loss (tracked in [kongest-kbr-sparse-first-packet-loss.md](/quest/0.24/kongest-kbr-sparse-first-packet-loss.md)); changing wire formats or breaking public APIs.

## Plan

Decided 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ fix `Adopters` usable-budget ranking alongside the verified `kongest` KBR and `kuic`/`qmux` stream-reset bugs in `0.22.0` (preserving `Allocator::set_target(Some(x))`'s public "probe up to `target` as given" contract at `rs/moq-net/src/model/bandwidth.rs:624`).

### Verified bugs to fix

1. **`kongest` `bw_probe_fill` stale state & `rtt_step_down.take()` coupling ([#15187](https://github.com/moq-dev/moq/pull/15187)):**
   - **`rs/kongest/src/bbr3/mod.rs:1255, 1290, 1319-1329, 2138, 2620`:** `bw_probe_fill` is reset to `ProbeFill::Waiting` only in `maybe_enter_probe_bw_refill()` (`:1290`). Both `adapt_long_term_model()` (`:1255`, precautionary refill) and `on_spurious_loss()` (`:2620`) call `start_probe_bw_refill()` directly without resetting `bw_probe_fill`. If the prior `ProbeBW_UP` reached `ProbeFill::Filling`, the next `ProbeBW_UP` starts in `Filling`, bypassing `bw_probe_wait` and causing `app_limited_loss()` (`:1835`) to discount congestion losses without sending duplicates. Reset `self.bw_probe_fill = ProbeFill::Waiting;` inside `start_probe_bw_refill()` only (do **not** reset it in `start_probe_bw_down()`, because `check_probe_loss` stays true during `Down`'s first round at `:1237-1242` and `app_limited_loss()` at `:1835` needs `check_probe_loss && bw_probe_fill == Filling` to judge losses from the just-finished filled `ProbeBW_UP`). Add a Kani proof assertion in `rs/kongest/src/bbr3/proofs.rs` verifying `bw_probe_fill == Waiting` on every `Refill` entry and initial `Up` entry (allowing `Available` and `Filling` afterward).
   - **`rs/kongest/src/bbr3/mod.rs:584-592, 1076, 1830, 2515-2528`:** `smoothed_rtt`, `discounted`, and `path_min_rtt` were placed inside `struct RttStepDown`. In `on_ack()` (`:2517`), activating `delay::Detector` calls `self.rtt_step_down.take()`, permanently deleting `rtt_step_down` and silently disabling `app_limited_loss()` (`:1830`) and `check_startup_high_loss()`'s `discounted` counter (`:1076`) whenever `delay_bound` is enabled. Decouple KBR path-baseline/loss-discounting state from `RttStepDown` into a separate struct that survives `delay::Detector` activation.
2. **`moq-net` `Adopters` usable-budget ranking & `Share`/`Lowest` headroom composition ([#15192](https://github.com/moq-dev/moq/pull/15192)):**
   - **`rs/moq-net/src/model/bandwidth.rs:38-44, 256-276, 1296-1303, 1689-1706`:** `State` derives `Ord` with raw `bitrate` before `unprobed`, so a probing 4.5 Mbps session (3.6 Mbps usable budget) beats an unprobed 4.0 Mbps session (4.0 Mbps usable budget) in `Adopters::set`. Rank `Adopters` by effective usable media budget instead of raw `State` tuple ordering, and verify nested `Share`/`Lowest` composition cannot silently drop `unprobed` or double-tax headroom, while keeping `Allocator::set_target(Some(x))`'s documented "probe up to `x` as given" contract (`bandwidth.rs:624`, `tests.rs:727-728`) intact.
3. **`js/qmux` `Credit.refund()` guard & `kuic` `Sender` model gap ([#15194](https://github.com/moq-dev/moq/pull/15194)):**
   - **`js/qmux/src/credit.ts:92-96`:** Add a fail-closed check in `Credit.refund(amount)` (`if (amount < 0n || amount > this.#used) throw new RangeError(...)`) so caller accounting bugs fail closed instead of driving `#used` negative and causing peer `FLOW_CONTROL_ERROR` disconnects.
   - **`rs/kuic/src/connection/streams/model.rs:94-95`:** Add a `SendPacket` transition to the exhaustive `Sender` model so the `pending.sent() > reliable_size` branch of `final_size = pending.sent().max(reliable_size)` is verified across partial transmits, `reset_at`, `STOP_SENDING`, and `DATA_BLOCKED`.

### Verification

- Add deterministic regression tests (failing without the fix) for:
  - Precautionary refill / spurious-loss reentry resetting `bw_probe_fill` and `delay_bound` + KBR `app_limited_loss` coexistence in `rs/kongest`, plus Kani proof in `rs/kongest/src/bbr3/proofs.rs`.
  - `Adopters` preferring a 4.0 Mbps unprobed session over a 4.5 Mbps probing session (3.6 Mbps usable) while `an_override_replaces_the_sum` preserves exact `set_target(Some(x))` probing in `rs/moq-net/src/model/bandwidth/tests.rs`.
  - `Credit.refund` rejecting negative / over-refund amounts in `js/qmux`, and `kuic` `Sender` model covering partial-transmit resets.
- Run `just rs fast kongest`, `just rs fast moq-net`, `just rs fast kuic`, `just js fast qmux`, Kani (`rs/kongest/src/bbr3/proofs.rs`), `nix develop --command just bench-kuic count` (per `rs/kuic/AGENTS.md`), and `just ci`.

Public API: none. Wire: none.

## Related

- [Investigate KBR path_min_rtt re-anchoring after a persistent propagation RTT rise](/quest/0.24/kongest-kbr-propagation-rtt-rise.md) - sibling `#15187` follow-up
- [Investigate KBR probe recovery after sparse first-packet-after-idle loss](/quest/0.24/kongest-kbr-sparse-first-packet-loss.md) - sibling `#15187` follow-up
- [#15187](https://github.com/moq-dev/moq/pull/15187), [#15192](https://github.com/moq-dev/moq/pull/15192), [#15194](https://github.com/moq-dev/moq/pull/15194) - source PRs audited
