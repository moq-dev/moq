# [S] The OBS connect-failure scenario passes under load

## Goal

The `connect failure` scenario in `cpp/obs/test/moq-source-test.cpp` passes
reliably under load. It is fixed at its synchronization cause, without
raising its 10 s `WaitFor` on `g_blank_calls`.

## Plan

Seen while validating [moq-dev/moq#10000](https://github.com/moq-dev/moq/pull/10000).
In the heaviest stress round (36 concurrent runs), the scenario failed twice
because its 10 s `WaitFor` on `g_blank_calls` timed out. It passed in every
lighter round and in `just obs test`.

A likely cause: the scenario reads its `g_blank_calls` baseline after
`createSource`, so if the failed connect blanks the source before that read,
the baseline already counts it and the `WaitFor` waits for a blank that never
comes. Reproduce it by slowing only the test, such as by pinning it to one core
with `taskset` or by delaying the test thread between `createSource` and the
baseline read. Don't load the host. Then take the baseline before the event it
counts, or wait on the event itself.

Decided 2026-11-29 (maintainer, /quest-run): ✅ m3 (rejected: m0, Skip),
because it was seen only under artificial load.
