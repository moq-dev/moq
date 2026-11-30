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

Reproduce it by slowing only the test, either by pinning it to one core with
`taskset` or by delaying the source's connect-failure path. Don't load the
host. Then find what the blank-frame callback waits on, and make the
test wait on that event.

Decided 2026-11-29 (maintainer, /quest-run): ✅ m3 (rejected: m0, Skip),
because it was seen only under artificial load.
