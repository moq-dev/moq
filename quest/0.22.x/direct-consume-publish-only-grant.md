# [S] Let a publish-only lite-07 session consume broadcasts directly

## Goal

A `moq-net` session that attaches only a publish origin can still read a peer's broadcast with `Session::consume_broadcast` on `moq-lite-07`, as one with no origin attached already can and as `@moq/net` already does (it always grants the peer publish, since it consumes on demand). Today the session grants the peer no publish, so the peer refuses the direct `SUBSCRIBE` with `Unauthorized` (found by CodeRabbit on [moq-dev/moq#11130](https://github.com/moq-dev/moq/pull/11130)). The fix updates `rs/moq-net/tests/integration/auth.rs` (`a_publish_only_session_grants_no_subscribe`) and `rs/libmoq/src/test/parity.rs` (`session_tokens_and_grants`), which pin today's rule.

## Plan

[Maintainer decision](https://github.com/moq-dev/moq/pull/11130#issuecomment-7644902811) ✅ Grant the peer publish rights on all paths whenever no subscribe origin is attached, matching `@moq/net` and the no-origin case. Only direct requests read these broadcasts. Keep an attached subscribe origin's path restrictions and the peer's subscribe grant unchanged. Update the grant tests above, exercise direct consumption on a publish-only session, and remove the publish-only caveat from the API and concept docs.

Rejected per-consume AUTH regrants because they add a round trip, and keeping and documenting the restriction because it leaves publish-only callers unable to consume directly.

## Related

- [Kixel-net split](/quest/m3/kixel-net/README.md) - single-session `consume_broadcast` landed with moq-dev/moq#11130
