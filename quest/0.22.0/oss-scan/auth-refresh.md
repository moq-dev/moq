# [M] Reach every credential with a revalidate push

## Goal

A revalidate push re-asks the decider about every credential a session holds or is presenting, and each repeated AUTH stream for one credential costs constant work.

## Plan

From the 2026-12-15 security scan (ANT-2026-VYHHEJ5U, O1H34G4S, E6BBF3Z8). The fix plan is in private advisory [GHSA-m348-r7h8-8rhh](https://github.com/moq-dev/moq/security/advisories/GHSA-m348-r7h8-8rhh). Keep its details out of the PR, commits, and test comments until it publishes.

[#12842](https://github.com/moq-dev/moq/pull/12842) and [#12999](https://github.com/moq-dev/moq/pull/12999) edit `rs/moq-relay/src/auth/refresh.rs`. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-VYHHEJ5U.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-O1H34G4S.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-E6BBF3Z8.
```
