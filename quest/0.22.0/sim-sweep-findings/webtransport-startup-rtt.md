# [S] Keep WebTransport startup within its RTT budget under reordered driver polls

## Goal

Identify why 0.5-RTT HTTP/3 SETTINGS or CONNECT stalls an extra flight under reordered driver polls and fix the delayed flight or measurement boundary so `sim_client::webtransport_startup` passes under random and PCT schedules with `KIO_SIM_PROBE=1`.

## Plan

Found by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648). Under `KIO_SIM_PROBE=1` (`random` seed 1), `moq-tokio` `sim_client::webtransport_startup` (`rs/moq-tokio/tests/integration/sim_client.rs:76-107`) measures raw QUIC at `300.036063 ms` and WebTransport at `600.036063 ms` (an extra full RTT past the `RTT/2 .. 3*RTT/2` bound).

Steps:
- Compare 0.5-RTT server HTTP/3 `SETTINGS` emission, client `CONNECT`, and readiness against the handshake packets in both raw QUIC and WebTransport runs on identical seeded paths.
- Fix the delayed flight (or the measurement boundary if setup work races the timer) while preserving the single-extra-RTT startup bound.
- Verify `sim_client::webtransport_startup` passes under both `random` and `pct` schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Related

- [Tune QUIC startup defaults and reconnect recovery in moq-tokio, kuic, and moq-net](/quest/0.22.x/quic-startup-reconnect-tuning.md) - open PR #11579 also edits `rs/moq-tokio/tests/integration/sim_client.rs`

## Closes

- [#12056](https://github.com/moq-dev/moq/issues/12056)
