# [S] Free a closed kuic connection's buffers and bound its closing period

## Goal

A closed connection holds no received data that nothing can read, and only our own timeouts decide how long closing and the handshake may take.

## Plan

From the 2026-12-15 security scan (ANT-2026-J68K72DQ). The fix plan is in private advisory [GHSA-7vvx-567c-2p57](https://github.com/moq-dev/moq/security/advisories/GHSA-7vvx-567c-2p57). Keep its details out of the PR, commits, and test comments until it publishes.

Waits still drain buffered data after a close (`rs/kuic/README.md`, Waits). Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-J68K72DQ.
```
