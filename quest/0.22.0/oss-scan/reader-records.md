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

Decided 2026-12-22 (maintainer, 0.22 release audit): decoupled from [proven-tail-shared-budget](/quest/0.22.0/proven-tail-shared-budget.md) (whose `#13080` was closed for redesign) so GHSA-h476 can land with a direct per-reader/per-session cap without blocking on a shared-pool ranking lock.

## Related

- [Proven tail shared budget](/quest/0.22.0/proven-tail-shared-budget.md) - sibling per-session tail cap redesign
