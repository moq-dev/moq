# [S] Release a kuic lease buffer once most of it is read

## Goal

An unread remainder pins at most twice its own size.

## Plan

From the 2026-12-15 security scan (ANT-2026-M9L3QYNN). The fix plan is in private advisory [GHSA-652f-rwr2-mr88](https://github.com/moq-dev/moq/security/advisories/GHSA-652f-rwr2-mr88). Keep its details out of the PR, commits, and test comments until it publishes.

[#10961](https://github.com/moq-dev/moq/issues/10961) edits the same file. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-M9L3QYNN.
```
