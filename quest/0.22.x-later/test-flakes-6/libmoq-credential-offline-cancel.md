# [XS] Fix flaky libmoq freeing_a_credential_offline_cancels_it test

## Goal

`libmoq` `test::freeing_a_credential_offline_cancels_it` (`rs/libmoq/src/test.rs:11100`) passes reliably under load without raising timeouts or adding retries, fixed at its root cause.

## Plan

Auto-planned per the 2026-11-05 standing flake rule after failing in a local `cargo nextest run` on [moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828) (`rs/libmoq/src/test.rs:11113`: `left: "cancelled", right: "later": the freed token never reached the peer`).

- Reproduce under load (slowing the code under test, never loading the host CPU) and check whether `moq_credential_free` races an in-flight reconnect before `server.admit()` or whether the test itself fails to synchronize on withdrawal settling before admitting the connection.
- Fix the race in `libmoq` or the test harness at the cause.

Public API: none. Wire: none.

## Closes

- [#10908](https://github.com/moq-dev/moq/issues/10908)
