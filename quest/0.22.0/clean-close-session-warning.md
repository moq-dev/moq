# [XS] A clean local close logs no session warning

## Goal

A session this side closes cleanly, such as `moq` exiting on SIGTERM or after
an export ends, logs at info, not `WARN moq_net::lite::session: session error
err=no error` plus a `subscribe error ... err=no error` for every open track.
Found reproducing [moq-dev/moq#9786](https://github.com/moq-dev/moq/issues/9786)
in [moq-dev/moq#11541](https://github.com/moq-dev/moq/pull/11541): the only
`no error` lines left on `main` come from this shutdown.

## Plan

- `lite/session.rs` `Driver::end` warns on every `Err`: a local clean close
  fails the protocol's reads with `SessionError::Cancel`, which reaches that
  arm. Report it as the clean close it is, keyed on the session's own close
  record (`Closing::is_local` or the cause it sent), not on the error's text.
- The subscriber's `subscribe error` warning (`lite/subscriber.rs`,
  `Recv::Reset`) needs the same: a reset caused by this side's clean close is
  not a subscribe error.
- A test closes a session cleanly with an open subscription and asserts, via
  `test_tracing`, that nothing logs at warn.

## Related

- [Route health](/quest/m3/route-health/README.md) - session-loss reporting
