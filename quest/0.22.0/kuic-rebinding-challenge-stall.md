# [S] kuic validates a rebound client that only sends small packets

## Goal

A server whose client rebinds and then sends only small packets still validates the new address: the PATH_CHALLENGE it owes there goes out within the anti-amplification budget those packets give, rather than waiting on the congestion controller's pacer while a lone ACK spends that budget. Validation then no longer times out and falls back to the address the client left, which stopped server-to-client data while both ends stayed alive. The send-rate cap (`Limits::send_rate`), a local policy that holds loss probes too and that relays use to enforce grants, keeps holding the challenge. No public API or wire change.

## Plan

Found by the round-4 outside review of [the path lifecycle](https://github.com/moq-dev/moq/pull/11240) (claude-fable-5-2), reproduced on one path at `f46625aac`, so pre-existing on `main` and left to this quest.

- What happens: after a client rebinds and sends only small packets, the server's PATH_CHALLENGE to the new address is held back. The delayed ACK then goes alone and spends most of the budget (38 of 90 bytes in the trace), leaving less than the smallest datagram a challenge fits. Validation times out (`PathTimer::PathValidation`), the server falls back to the address the client left (`Conn::fall_back`), and every later keep-alive repeats this. The traced runs had a collapsed pacer (one deadline 44 minutes out); a healthy pacer releases the challenge at once.
- Reproduce it first and name the limiter: `transmit_on` (`rs/kuic/src/connection/mod.rs`) holds a datagram for the congestion controller's pacer (`congestion.pace`) and, separately, for the send-rate cap (`send_rate`), which holds loss probes too.
- Fix, two parts. Let a pending PATH_CHALLENGE skip the congestion pacer as a loss probe does, so the packet that validates the path is never the one the pacer holds; the anti-amplification limit still bounds it. And while an unvalidated path's challenge waits on any limiter, send no packet of ACKs alone there, so the budget the small packets gave stays for the challenge once the limiter releases it, rather than exempting the send-rate cap.
- Test, on both routes: a client rebinds and sends only PINGs of about 30 bytes; with a congestion controller whose pacer holds the server's sends, the server validates the new address and its stream data reaches the client, and with a send-rate cap holding the challenge, no ACK alone spends the budget while it waits; both fail on `main`.
- If `rs/kuic/src/fuzz/connection/hostile.rs` is on `main` by then (it lands with [the path lifecycle](https://github.com/moq-dev/moq/pull/11240)), let its honest mode rebind, which it leaves out for this stall, and run it to show honest rebinding runs deliver every byte.
- Count with `nix develop --command just bench-kuic count` (a change under `rs/kuic/src/`).

Public API: none. Wire: none.

## Related

- [kuic opens, validates, and abandons extra paths](https://github.com/moq-dev/moq/pull/11240) - where it was found
- [kuic moves traffic off a silent path](https://github.com/moq-dev/moq/pull/11395) - data rides another live path while a rebinding validates, which the stall can still hold on one path
