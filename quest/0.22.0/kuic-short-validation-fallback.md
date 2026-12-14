# [S] kuic keeps a rebound address validated through a short datagram

## Goal

A server that validated a rebound client's new address through a short PATH_CHALLENGE (one the anti-amplification limit kept under 1200 bytes) does not fall back to the address the client left when the full-size challenge that follows (RFC 9000 §8.2.1) times out only because a local limit held it. Under a send-rate cap (`Limits::send_rate`) slower than the validation timeout, a rebinding then settles instead of looping through migrate, short validation, and fall back on every keep-alive. No public API or wire change.

## Plan

Decided 2026-12-13 (maintainer, `/quest-run`): ✅ when the full-size re-challenge after a short validation times out, keep the validated rebound address and treat the timeout as an MTU failure (keeping `min_mtu`-size limits and letting MTU discovery take over) (rejected: timing the re-challenge validation timer from send time instead of queue time; leaving it as misconfiguration).

Found by [the rebinding challenge stall fix](https://github.com/moq-dev/moq/pull/11515): with a 200 B/s cap, `rebinding_holds_acks_for_a_capped_challenge` in `rs/kuic/src/tests/rebinding.rs` logs "path validated through a short datagram, challenging again" and then "path validation failed" each cycle. `received_path_response` (`rs/kuic/src/connection/mod.rs`) sets `validated` and clears `prev.challenge` but keeps `p.prev` and re-arms `PathTimer::PathValidation`, so the timer's `fall_back` returns to a dead address the new one already proved it replaced. Data still arrives, a challenge-sized piece per cycle.

- Reproduce it with a test asserting the server stays on the rebound address once it validated it short, and that it fails on `main`.
- Keep the validated address on re-challenge timeout and treat the timeout as an MTU failure (`min_mtu`-size limits, handing off to MTU discovery), keeping a full-size path that never answers handled per RFC 9000 §8.2.1 or §14.

## Related

- [kuic validates a rebound client that only sends small packets](https://github.com/moq-dev/moq/pull/11515) - where it was found
