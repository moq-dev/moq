# [M] Merge egress billing records per packet

## Goal

Egress stats hold memory proportional to unacknowledged packets, not frames, and count the same bytes as today.

## Plan

From the 2026-12-15 security scan (ANT-2026-3TDQTIGS). The fix plan is in private advisory [GHSA-7g9g-mxcm-x584](https://github.com/moq-dev/moq/security/advisories/GHSA-7g9g-mxcm-x584). Keep its details out of the PR, commits, and test comments until it publishes.

Decided 2026-12-22 (maintainer, 0.22 release audit after closing [moq-dev/moq#13226](https://github.com/moq-dev/moq/pull/13226)): ✅ keep per-packet egress accounting simple; forbid custom `u128`-bitmap frame-packing queues, preserve live delivered-byte timing, and keep exact qmux reset byte totals (no 128-byte undercounting).

Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-3TDQTIGS.
```
