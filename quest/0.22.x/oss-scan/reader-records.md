# [M] Bound reader records left by unnamed gaps

## Goal

A reader's records, and the work to settle them, stay bounded when a publisher leaves gaps between groups unexplained.

## Plan

From the 2026-12-15 security scan (ANT-2026-1ETX0JR8). The fix plan is in private advisory [GHSA-h476-x5mf-hvg9](https://github.com/moq-dev/moq/security/advisories/GHSA-h476-x5mf-hvg9). Keep its details out of the PR, commits, and test comments until it publishes.

Related: [#12936](https://github.com/moq-dev/moq/issues/12936) and [#12931](https://github.com/moq-dev/moq/issues/12931). Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-1ETX0JR8.
```

## Required

- [Proven tail shared budget](/quest/0.22.x/proven-tail-shared-budget.md) - the budget this charges
