# [S] Default QUIC MTU discovery on, default kuic congestion to KBR, and drop dead BBR3 fields

## Goal

`moq-tokio` and `moq-uring` enable QUIC path MTU discovery (`mtu_discovery`) by default (matching `kuic`), `kuic::transport::Config::default()` uses KBR (`kongest::bbr3::Config::kbr()`) by default (matching `moq-tokio` and `moq-uring`), and the 9 unreachable private `Option<f64>` fields on `kongest::bbr3::Config` are deleted.

Non-goals: removing the `--quic-mtu-discovery` / `mtu_discovery` opt-out knob, or changing `kongest::bbr3::Config::default()` itself (which stays spec-faithful plain BBRv3).

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Flip `mtu_discovery` default to `true` in `moq-tokio` and `moq-uring` AND switch `kuic`'s default congestion controller from plain BBRv3 to KBR (rejected: keeping `kuic` on plain BBRv3; keeping `mtu_discovery` off in `moq-tokio`/`moq-uring`).
- ✅ Delete the 9 dead private `Option<f64>` gain/margin fields on `kongest::bbr3::Config` (rejected: keeping them).

Steps:
- `rs/moq-tokio/src/quic.rs`: resolve `Config::mtu_discovery` with `.unwrap_or(true)` (line 808), update doc comments (`Defaults to on`), update `doc/bin/relay/config.md` (`mtu_discovery = true`), and update unit tests asserting `!quic.mtu_discovery`. Note downstream impact: `moq-dev/obs` passes tri-state `None`, so OBS automatically gains PMTUD.
- `rs/moq-uring/src/quic/transport.rs`: default `Config::mtu_discovery` to `true` (line 59), or inherit `congestion`, `mtu_discovery`, and `handshake_timeout` directly from `kuic::transport::Config::default()` once `kuic` defaults to KBR (eliminating duplicate defaults), and update its doc comment.
- `rs/kuic/src/config/transport/mod.rs`: change `Default::default()` `congestion` (line 350) from `congestion::bbr3::Config::default()` to `congestion::bbr3::Config::kbr()`.
- `rs/kongest/src/bbr3/mod.rs`: delete the 9 private `Option<f64>` fields on `bbr3::Config` (`startup_pacing_gain`, `default_pacing_gain`, `probe_bw_down_pacing_gain`, `probe_bw_up_pacing_gain`, `probe_bw_up_cwnd_gain`, `probe_rtt_cwnd_gain`, `drain_pacing_gain`, `pacing_margin_percent`, `default_cwnd_gain`) that are always `None` with no public setters, along with their `.unwrap_or(...)` reads.
- Check `rs/kuic/AGENTS.md` performance/measurement rules and run targeted `kuic`, `kongest`, `moq-tokio`, and `moq-uring` tests.

Public API: default behavior change only (no signature or CLI flag break). Wire: none.
