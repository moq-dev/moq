# [S] Stop kept kio waiters from stacking registrations

## Goal

A `kio::Waiter` kept across polls holds at most one registration per list, however many wait lists it has seen.

## Plan

From the 2026-12-15 security scan (ANT-2026-PRC773BJ). The fix plan is in private advisory [GHSA-rhgj-v8h5-7g8v](https://github.com/moq-dev/moq/security/advisories/GHSA-rhgj-v8h5-7g8v). Keep its details out of the PR, commits, and test comments until it publishes.

Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-PRC773BJ.
```

## Related

- [kio drops Park::hold](/quest/0.23/kio-drop-park-hold.md) - the next change to the same type
