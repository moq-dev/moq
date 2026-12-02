# [M] Move open subscriptions off the WebSocket fallback when QUIC connects

## Goal

When `moq_net::reconnect` upgrades from the WebSocket fallback to a preferred QUIC or WebTransport session, open live subscriptions seamlessly move onto the preferred session (re-subscribing from the live edge) and the old fallback session drains and closes cleanly without aborting active subscriptions with `Error::GoawayTimeout`.

Non-goals: changing `moq-lite` wire formats or public reconnect APIs.

## Plan

Filed from [moq-dev/moq#10372](https://github.com/moq-dev/moq/issues/10372).

`Predecessor::poll_idle` and `Predecessor::poll` (`rs/moq-net/src/reconnect.rs`) close the fallback session only once it carries no open subscription or fetch, otherwise aborting it at the handover deadline with `Error::GoawayTimeout`. Because live subscriptions on the fallback session never end by themselves, leaving the fallback breaks open subscriptions whenever QUIC answers after WebSocket won the initial dial.

Steps:
- Reproduce in a deterministic paused-clock test: delay the relay's QUIC listener so the first session connects on WebSocket, subscribe to a live track, then allow QUIC to connect and verify delivery continues across the switch while the fallback session closes cleanly.
- Move open subscriptions onto the preferred session (mirroring GOAWAY handover / route switching) before draining the fallback predecessor.
- Check `js/net` reconnect / fallback handover parity if applicable, and run `/verify-reconnect` to update or verify the reconnect TLA+ model.

Public API: none. Wire: none.

## Closes

- [#10372](https://github.com/moq-dev/moq/issues/10372)
