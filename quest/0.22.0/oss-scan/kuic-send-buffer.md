# [M] Charge kuic's send window for the memory it holds

## Goal

A stream's send window covers the allocations it pins, not just the payload bytes still unacknowledged.

## Plan

From the 2026-12-15 security scan (ANT-2026-UYD7O2Y1, 8J4UCB1D, CFJT9JGC). The fix plan is in private advisory [GHSA-c6r8-xmvj-2336](https://github.com/moq-dev/moq/security/advisories/GHSA-c6r8-xmvj-2336). Keep its details out of the PR, commits, and test comments until it publishes.

Decided 2026-12-22 (maintainer, 0.22 release audit after closing [moq-dev/moq#13241](https://github.com/moq-dev/moq/pull/13241)): ✅ forbid raw-address `Bytes` adjacency heuristics and require no 64-byte small-write regression in `just bench-kuic count`.

Run `just bench-kuic count` on the send path. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-UYD7O2Y1.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-8J4UCB1D.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-CFJT9JGC.
```
