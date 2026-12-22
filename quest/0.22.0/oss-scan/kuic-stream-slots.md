# [M] Hold a kuic stream slot until all its state is gone

## Goal

Stream state on either side is bounded by our own `max_streams`.

## Plan

From the 2026-12-15 security scan (ANT-2026-98GN8I2Y, K07J76K2). The fix plan is in private advisory [GHSA-m9jw-q2hw-hv5h](https://github.com/moq-dev/moq/security/advisories/GHSA-m9jw-q2hw-hv5h). Keep its details out of the PR, commits, and test comments until it publishes.

Opens can now wait on our own limit as well as the peer's, so check that callers don't treat that as an error. Shares `streams/state.rs` with [kuic-control-queue](/quest/0.22.0/oss-scan/kuic-control-queue.md), which is smaller and should land first. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-98GN8I2Y.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-K07J76K2.
```
