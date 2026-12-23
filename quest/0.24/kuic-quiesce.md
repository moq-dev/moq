# [M] Close WebTransport sessions without rescanning every stream

## Goal

Closing a WebTransport session costs work linear in its streams, on tokio and `io_uring`.

## Plan

From the 2026-12-15 security scan (ANT-2026-Z3Q65VK8).

`quiesce_poll` (`rs/kuic/src/connection/mod.rs`) rebuilds its `keep` set and walks every stream on each poll, and every ended stream wakes it. Keep the state between polls: pass `keep` once, hold the set of streams still open, and revisit only those that changed.

Check [Chromium's close fix](/quest/parked/chromium-close-quiesce.md) first. If a shipping Chrome has it, delete the feature instead and finish that quest. Benchmark over open streams. Public API: none (`_quiesce` is private). Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-Z3Q65VK8.
```
