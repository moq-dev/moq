# [S] Let a publish-only lite-07 session consume broadcasts directly

## Goal

A `moq-net` session that attaches only a publish origin can still read a peer's broadcast with `Session::consume_broadcast` on `moq-lite-07`, as one with no origin attached already can and as `@moq/net` already does (it always grants the peer publish, since it consumes on demand). Today the session grants the peer no publish, so the peer refuses the direct `SUBSCRIBE` with `Unauthorized` (found by CodeRabbit on [moq-dev/moq#11130](https://github.com/moq-dev/moq/pull/11130)). The fix updates `rs/moq-net/tests/integration/auth.rs` (`a_publish_only_session_grants_no_subscribe`) and `rs/libmoq/src/test/parity.rs` (`session_tokens_and_grants`), which pin today's rule.

## Waiting

- Maintainer: How should a lite-07 session with a publish origin and no subscribe origin grant the peer publish, so `consume_broadcast` works there?
  - Grant all whenever no subscribe origin is attached (Recommended) - matches `@moq/net` and the no-origin case; only direct consumes read what the peer publishes, so the wider grant admits nothing new
  - Grant only the paths direct consumes name, by in-band AUTH regrant - precise, but adds a regrant per consume and waits on its round trip
  - Keep "a missing half grants nothing" and document that `consume_broadcast` on lite-07 needs no origin or a subscribe origin

## Related

- [Kixel-net split](/quest/m3/kixel-net/README.md) - single-session `consume_broadcast` landed with moq-dev/moq#11130
