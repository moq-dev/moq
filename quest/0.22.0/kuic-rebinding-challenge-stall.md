# [S] kuic validates a rebound client that only sends small packets

## Goal

A server whose client rebinds and then sends only small packets still validates the new address: the PATH_CHALLENGE it owes there goes out within the anti-amplification budget those packets give, rather than waiting on the pacer while a lone ACK spends that budget. Validation then no longer times out and falls back to the address the client left, which stopped server-to-client data while both ends stayed alive. No public API or wire change.

## Plan

Found by the round-4 outside review of [the path lifecycle](https://github.com/moq-dev/moq/pull/11240) (claude-fable-5-2), reproduced on one path at `f46625aac`, so pre-existing on `main` and left to this quest.

- What happens: after a client rebinds and sends only small packets, the server's PATH_CHALLENGE to the new address is held by the pacer. The delayed ACK then goes alone and spends most of the budget (38 of 90 bytes in the trace), leaving less than the smallest datagram a challenge fits. Validation times out (`PathTimer::PathValidation`), the server falls back to the address the client left (`Conn::fall_back`), and every later keep-alive repeats this. The traced runs had a collapsed pacer (one deadline 44 minutes out, as a small `Limits::send_rate` gives); a healthy pacer releases the challenge at once.
- Fix: let a pending PATH_CHALLENGE skip the pacer as a loss probe does (`rs/kuic/src/connection/mod.rs`, where `transmit` asks the pacer), so the packet that validates the path is never the one held; the anti-amplification limit still bounds it. The alternative, not spending an unvalidated path's budget on a lone ACK while its challenge is unsent, leaves the challenge waiting on the pacer, so validation still stalls under a long pacing delay.
- Test, on both routes: a client rebinds and sends only PINGs of about 30 bytes while a small send rate holds the server's pacer; the server validates the new address and its stream data reaches the client, failing on `main`.
- Once the path lifecycle lands, let its hostile fuzz run's honest mode rebind (`rs/kuic/src/fuzz/connection/hostile.rs`, which leaves rebinding out of honest runs for this), and run it to show honest rebinding runs deliver every byte.
- Count with `nix develop --command just bench-kuic count` (a change under `rs/kuic/src/`).

Public API: none. Wire: none.

## Related

- [kuic opens, validates, and abandons extra paths](https://github.com/moq-dev/moq/pull/11240) - where it was found
- [Failover and path API](/quest/m3/quic-multipath/failover-and-api.md) - a data path can sit in this state
