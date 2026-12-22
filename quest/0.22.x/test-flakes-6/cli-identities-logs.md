# [XS] moq-cli's identities tests print the relay and client logs when they fail

## Goal

When a test in `rs/moq-cli/src/integration/identities.rs` fails, its output
includes the relay's and the client's `tracing` events from that test, so the next
[catalog protocol violation](/quest/0.22.x/test-flakes-6/cli-integration-load-hangs.md)
leaves a trace. A passing run prints nothing.

## Plan

`identities.rs` installs no subscriber today, so the only evidence is the
`unwrap` panic with `Moq(ProtocolViolation)`, as in
[moq-dev/moq#11625](https://github.com/moq-dev/moq/pull/11625). Install one that
writes through the test writer, which nextest prints only on failure, as
`rs/moq-tokio/tests/integration/broadcast.rs` does. Log at `debug` for `moq_net`
and `moq_relay`, and check that a forced failure shows the catalog subscription's
first error and the relay's end of the request. Add a missing event at the
`Messages::poll_message` early end (`rs/moq-net/src/ietf/request_stream.rs`) if
that error is not logged.

Public API and wire unchanged.
