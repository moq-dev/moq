# [M] Prove kongest congestion-controller arithmetic invariants with Kani

## Goal

Kani harnesses under Nightly `just rs kani` prove concrete arithmetic and bound invariants across every congestion controller in `rs/kongest/src/` (`bbr3`, `cubic`, `gcc`, `scream`): congestion window, pacing rate, RTT estimators, and loss/ECN accounting never overflow, divide by zero, or collapse below minimum bounds on arbitrary peer ACKs, ECN counts, and monotonic timestamps.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split `rs/kongest` Kani arithmetic proofs out of monolithic `quic-and-congestion.md` into this focused single-tool quest, correcting the controller list to match `rs/kongest/src/lib.rs:17-27` (`bbr3`, `cubic`, `#[cfg(feature = "lab")] gcc`, `#[cfg(feature = "lab")] scream`, dropping non-existent `NewReno`).

Scope:
- Add bounded Kani harnesses (wired into Nightly `just rs kani`) for `bbr3`, `cubic`, `gcc`, and `scream` verifying:
  - No integer overflow, underflow, or division by zero in `on_ack`, `on_congestion_event`, RTT updates, and pacing-rate computation for arbitrary inputs.
  - Congestion window stays within `[min_cwnd, max_cwnd]` and pacing rate stays non-zero after any sequence of ACK/loss/ECN events.
- Fix small non-breaking arithmetic bugs inline with unit regressions; file issues for larger ones.

Public API: none. Wire: none.

## Related

- [Congestion control simulation](/quest/m3/kuic-cc-sim/README.md) - behavioral simulation sweeps for `kongest`
