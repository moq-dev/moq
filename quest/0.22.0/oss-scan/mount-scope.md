# [S] File routes with their mounts

## Goal

A session can never serve a path inside one of its read-only mounts.

## Plan

From the 2026-12-15 security scan (ANT-2026-K52RD215). The fix plan is in private advisory [GHSA-f2xw-hgcf-h6g8](https://github.com/moq-dev/moq/security/advisories/GHSA-f2xw-hgcf-h6g8). Keep its details out of the PR, commits, and test comments until it publishes.

Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-K52RD215.
```

## Related

- [Origin scope model](/quest/0.23/origin-scope/model.md) - reworks this struct and inherits the regression test
