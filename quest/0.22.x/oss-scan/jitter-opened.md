# [S] Track the jitter buffer's earliest deadline

## Goal

Pushing a frame during a timestamp jump costs constant time.

## Plan

From the 2026-12-15 security scan (ANT-2026-OG4CYMPH). `opened()` (`rs/moq-mux/src/jitter.rs`) scans every queued frame of every track for each push while a track is on the previous generation. Keep the current generation's earliest queued deadline as state, and assert it equals the scan under `debug_assertions`. Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-OG4CYMPH.
```
