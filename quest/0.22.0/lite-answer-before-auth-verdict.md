# [M] Answer a lite-07 client's first ANNOUNCE_REQUEST without waiting a round trip for its AUTH_OK

## Goal

A client discovers a broadcast its moq-net server already announced one round trip after connecting, down from two.

## Plan

Found by [moq-dev/moq#11530](https://github.com/moq-dev/moq/pull/11530). That PR sends a non-routing client's first `ANNOUNCE_REQUEST` at 0 RTT, but measured end to end (`rs/moq-net/tests/integration/startup_rtts.rs`, 100 ms RTT, `moq-lite-07`) discovery still takes 200 ms. The server reads the request only after `publish.auth.poll_setup_answered` resolves (`RouteStream`'s `Reading::Setup` in `rs/moq-net/src/lite/subscriber/route_stream.rs`), which waits for the client's `AUTH_OK` to the server's own connection credential. The client sends that `AUTH_OK` when the server's `AUTH` reaches it at 1 RTT, so it lands at 1.5 RTT. Removing that wait in an experiment brought discovery to 100 ms. The wait keeps a server's answer from advertising, and then ending, claims outside the grant the client gives it (`Answer::new` in `rs/moq-net/src/lite/publisher/routed.rs`).

Public API: none for the first two options. Wire: only the second option changes the wire, in `moq-lite-08-wip` and its draft.

## Waiting

- Maintainer: How should a moq-net server answer a lite-07 client's first ANNOUNCE_REQUEST without waiting 1.5 RTT for the client's AUTH_OK to its own credential?
  - Carry the client's verdict in its first flight (Recommended) - in `moq-lite-08-wip`, the client sends its verdict on the server's connection credential at once, since it computes that verdict locally from its own origins. That saves the round trip without an answer that could later end what it advertised. It changes the wire and draft for the next version only, and lite-07 keeps two round trips.
  - Answer before the verdict - the server answers a non-routing peer's requests at once from the unrestricted pre-verdict grant and narrows when the AUTH_OK lands. This needs no wire change and helps lite-07, but a client that grants the server less sees claims start and then end.
  - Keep two round trips - accept the current cost and drop this quest.

## Related

- [Emit server 0.5-RTT HTTP/3 SETTINGS in moq-tokio and kuic](/quest/0.22.x/webtransport-half-rtt-settings.md) - another startup round trip
