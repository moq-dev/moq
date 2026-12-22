# [S] Skip unchanged miss probes before walking the span

## Goal

A miss probe that finds nothing changed costs constant time.

## Plan

From the 2026-12-15 security scan (ANT-2026-MQHA3LTD).

In `rs/moq-net/src/model/track/miss.rs`, `bounded_misses` rebuilds the awaited set, walking every fed, dropped, and lost run, before the `unchanged` exit. Compare the three revisions first, and look up only the runs overlapping the target span. Benchmark over skip runs, including a skip that arrives while a bounded reader waits. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-MQHA3LTD.
```
