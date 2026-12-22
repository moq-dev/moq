# [M] Build a stats root view only when someone reads it

## Goal

With `stats.roots` on, memory follows the root views being read.

## Plan

From the 2026-12-15 security scan (ANT-2026-7DB1IOHA). The fix plan is in private advisory [GHSA-c9x5-ffhx-28vf](https://github.com/moq-dev/moq/security/advisories/GHSA-c9x5-ffhx-28vf). Keep its details out of the PR, commits, and test comments until it publishes.

Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-7DB1IOHA.
```

## Related

- [Per-level stats](/quest/0.23/stats-scoped-per-level.md) - replaces `stats.roots` and must keep this property
