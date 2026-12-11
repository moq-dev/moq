# [S] Mock the clock in moq-auth and relay auth tests

## Goal

No `moq-auth` test (~100: `Grant::deadline`, `Key::verify`, `serve::Policy::verify`, test `create_test_claims` helpers) or `moq-relay` integration auth helper (~20) reaches the host wall under `KIO_DENY_HOST_WALL=1`.

## Plan

- Fix the shared claim and token helpers to issue and verify against a mocked clock; keep `host_time()` only for tests on real sockets or processes.
