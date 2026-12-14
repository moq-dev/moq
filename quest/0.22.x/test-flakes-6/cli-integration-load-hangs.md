# [M] moq-cli: opening a catalog fails during macOS workspace tests

## Goal

The real-relay identities tests open the catalog and follow replacement
routes reliably in a macOS workspace run. Trace the IETF catalog failure
to its source and add a deterministic regression test. Keep the watchdogs
and add no retries.

## Plan

Found in [moq-dev/moq#11625](https://github.com/moq-dev/moq/pull/11625).
Two macOS aarch64 `just check` runs failed one then three identities tests.
In the second, `ietf22` failed after 27 s at
`rs/moq-cli/src/integration/identities.rs:178`. The initial
`viewer.request` succeeded. Opening the held broadcast's catalog via
`Source::catalog` returned `Moq(ProtocolViolation)`. The cold claim timed
out at line 548 and the other claim lost its route event at line 411.
Both claims use lite-07, so neither exercises the newly boxed IETF driver.

A workspace run with fail-fast disabled failed 10 of 14,442 tests after
17–48 s, including `ietf22`, `lite07`, the cold claim, listen drain, RTSP,
two imports and three reports. The separate `cargo nextest run -p moq-cli`
passed 257 tests in 8.7 s. It omitted the workspace recipe's
`KIO_LOCK_ORDER=1`, so it does not isolate concurrency.

Decided 2026-12-13 (afk, /quest-afk): leave the known import, RTSP and
report timeouts with the [lock-order investigation](/quest/0.22.0/moq-cli-tests-crash-under-full-run.md).
Trace the first error on the catalog subscription and the peer's stream
end with the checker enabled. Compare the same fixture on the unboxed
base before attributing the violation to delay or the allocation. Check
whether the remaining drain and catalog timeouts share the checker's
stall. Slow only the test's own session when reproducing it.

Public API and wire unchanged.
