# [M] Prove kongest congestion-controller arithmetic invariants with Kani

## Goal

Kani harnesses under Nightly `just rs kani` prove concrete arithmetic and bound invariants across every congestion controller in `rs/kongest/src/` (`bbr3`, `cubic`, `gcc`, `scream`): congestion window, pacing rate, RTT estimators, and loss/ECN accounting never overflow, divide by zero, or collapse below minimum bounds on arbitrary peer ACKs, ECN counts, and monotonic timestamps.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split `rs/kongest` Kani arithmetic proofs out of monolithic `quic-and-congestion.md` into this focused single-tool quest, correcting the controller list to match `rs/kongest/src/lib.rs:17-27` (`bbr3`, `cubic`, `#[cfg(feature = "lab")] gcc`, `#[cfg(feature = "lab")] scream`, dropping non-existent `NewReno`).

Scope:
- Add bounded Kani harnesses (wired into Nightly `just rs kani`) for `bbr3`, `cubic`, `gcc`, and `scream` verifying:
  - No integer overflow, underflow, NaN/Inf propagation, or division by zero in `Controller::on_sent`, `on_ack`, `on_loss`, `on_ce`, `on_mtu_update`, RTT updates, and `pace()` across arbitrary inputs.
  - `Controller::window()` stays non-zero and at or above each controller's configured minimum window floor (never collapsing to zero or wrapping) and pacing intervals remain finite after any sequence of ACK/loss/ECN events.
- Fix small non-breaking arithmetic bugs inline with unit regressions; file issues for larger ones.

Public API: none. Wire: none.

## Related

- [Congestion control simulation](/quest/m3/kuic-cc-sim/README.md) - behavioral simulation sweeps for `kongest`
