# [M] moq-cli: an IETF viewer's catalog open fails with a protocol violation

## Goal

The real-relay identities test `ietf22` opens the held broadcast's catalog
reliably. Trace the failure below to its source and add a deterministic
regression test. Keep the watchdogs and add no retries.

## Plan

Found in [moq-dev/moq#11625](https://github.com/moq-dev/moq/pull/11625) on
macOS aarch64, at
[7b913b3](https://github.com/moq-dev/moq/commit/7b913b37bcc1c3bfae6892d7357df2ad3c43d814).
In a workspace `just check`, `ietf22` failed after 27 s at
`rs/moq-cli/src/integration/identities.rs:178`. The initial `viewer.request`
succeeded. Opening the catalog with `Source::catalog` then returned
`Moq(ProtocolViolation)`. No logs survive.

[moq-dev/moq#11725](https://github.com/moq-dev/moq/pull/11725) fixed the stall
behind that run's timeouts: the lock-order checker had been unwinding while
holding its graph mutex. [moq-dev/moq#12336](https://github.com/moq-dev/moq/pull/12336)
then showed on mini that the timeouts are gone. A full workspace run on `main`
passes, and the identities tests pass even when the whole process is frozen
and resumed (SIGSTOP/SIGCONT) to run longer than 27 s. On the parent of
#11725, the same tests took 5–8 s, and 6 runs of `ietf22` slowed to 22–29 s
also passed. Neither base reproduced the violation, so no PR is shown to have
fixed it, and the epic's rule to delete a flake fixed on `main` does not
apply.

Freezing the whole process pauses the relay and the viewer together, so it
does not change their relative scheduling. Reproduce that difference instead,
with the scripted transport or the QUIC simulator. Leads:

- The SUBSCRIBE request stream ends before SUBSCRIBE_OK or REQUEST_ERROR.
  `Messages::poll_message` (`rs/moq-net/src/ietf/request_stream.rs`) turns that
  early end into `ProtocolViolation`, which the subscriber reads through
  `rs/moq-net/src/ietf/subscriber/tracks.rs`.
- A session failure rejects the pending subscription.
- The subscriber aborts the track with it: an invalid END_OF_TRACK or a group
  past the declared end (`rs/moq-net/src/ietf/subscriber.rs`), or an end the
  track state refuses (`rs/moq-net/src/model/track/state.rs`).

[The identities tests log](/quest/0.22.x/test-flakes-6/cli-identities-logs.md)
records the first error on the catalog subscription and the relay's end of that
request or session. From that trace, add the regression test in moq-net at the ordering
the trace shows.

Public API and wire unchanged.

## Required

- [The identities tests log](/quest/0.22.x/test-flakes-6/cli-identities-logs.md) - without it a recurrence leaves only the panic

## Waiting

- moq-dev/moq: `ietf22` fails this way again after those logs land, and the output is kept, since [the last attempt](https://github.com/moq-dev/moq/pull/12732) closed for patching without a trace. Check failed `main` and Nightly runs, and open issues, for `identities.rs` with `ProtocolViolation`.
