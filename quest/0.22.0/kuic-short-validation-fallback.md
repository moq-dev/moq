# [S] kuic keeps a rebound address validated through a short datagram

## Goal

A server that validated a rebound client's new address through a short PATH_CHALLENGE (one the anti-amplification limit kept under 1200 bytes) does not fall back to the address the client left when the full-size challenge that follows (RFC 9000 §8.2.1) times out only because a local limit held it. Under a send-rate cap (`Limits::send_rate`) slower than the validation timeout, a rebinding then settles instead of looping through migrate, short validation, and fall back on every keep-alive. No public API or wire change.

## Plan

Found by [the rebinding challenge stall fix](https://github.com/moq-dev/moq/pull/11515): with a 200 B/s cap, `rebinding_holds_acks_for_a_capped_challenge` in `rs/kuic/src/tests/rebinding.rs` logs "path validated through a short datagram, challenging again" and then "path validation failed" each cycle. `received_path_response` (`rs/kuic/src/connection/mod.rs`) sets `validated` and clears `prev.challenge` but keeps `p.prev` and re-arms `PathTimer::PathValidation`, so the timer's `fall_back` returns to a dead address the new one already proved it replaced. Data still arrives, a challenge-sized piece per cycle.

- Reproduce it with a test asserting the server stays on the rebound address once it validated it short, and that it fails on `main`.
- Fix per the decision below, keeping a full-size path that never answers handled per RFC 9000 §8.2.1 or §14.

## Waiting

- Maintainer: when the full-size re-challenge after a short validation times out, what should a server do?
  - Keep the validated address and treat the timeout as an MTU failure (Recommended) - the address is proven, so the fall back only strands the connection; the path keeps `min_mtu`-size limits and MTU discovery takes over
  - Time the re-challenge's validation timer from when it goes out, not when it is queued - also covers a cap holding the first challenge, but a challenge a limit never releases would then never time out
  - Leave it - the cap is a local policy and a cap slower than the validation timeout is a misconfiguration

## Related

- [kuic validates a rebound client that only sends small packets](https://github.com/moq-dev/moq/pull/11515) - where it was found
