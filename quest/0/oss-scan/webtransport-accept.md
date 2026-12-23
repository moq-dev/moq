# [M] Bound WebTransport stream classification in moq-tokio and moq-uring

## Goal

Before and after SETTINGS, a WebTransport connection holds only streams whose credit the peer has not got back, one poll does a bounded amount of accept work, and a session the peer has closed ends.

## Plan

From the 2026-12-15 security scan (ANT-2026-SHZ9R8LM, AGBAY75H, SQ6JZKG5). The fix plan is in private advisories [GHSA-pf77-vfvc-77h3](https://github.com/moq-dev/moq/security/advisories/GHSA-pf77-vfvc-77h3) and [GHSA-3xc6-88wj-wj8c](https://github.com/moq-dev/moq/security/advisories/GHSA-3xc6-88wj-wj8c). Keep their details out of the PR, commits, and test comments until they publish.

Fix both runtimes, sharing the logic where they can. `log_header_error` logs at debug. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-SHZ9R8LM.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-AGBAY75H.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-SQ6JZKG5.
```
