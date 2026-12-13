# [S] moq-tokio: migrate::a_migrated_session_closes_once_nothing_flows skips a group under a full run

## Goal

Find and fix why `moq-tokio`'s `migrate::a_migrated_session_closes_once_nothing_flows` can deliver the client's `down` subscription with a hole across a GOAWAY migration during a full run, and add a regression check that fails before the fix.

## Plan

Seen once in a local `just check` while [moq-dev/moq#11537](https://github.com/moq-dev/moq/pull/11537) ran (Linux x86_64, 1.1 s instead of the usual 0.45 s): `assert_contiguous("the client", ..)` at `rs/moq-tokio/tests/integration/migrate.rs:172` saw `[1, 2, 4, 5, ...]`, so group 3 was skipped around the handover. It passed 3 times alone and 8 times pinned to one core with `taskset`. That PR changes only fetched-group retries, which a subscription's groups don't take. Record which session delivered groups 2 to 4 and how group 3 ended on the old one (dropped, reset, or never sent). Then check whether the replacement's subscription starts past a group the old session never finished delivering. Reproduce by slowing only the code under test (pinning, or injected delays around the GOAWAY), fix the cause, and add no retry.

Public API: none. Wire: none.
