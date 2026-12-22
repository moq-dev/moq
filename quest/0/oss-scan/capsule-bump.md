# [XS] Take the web-transport-proto capsule fix

## Goal

moq-tokio reads WebTransport capsules with a `web-transport-proto` release whose reader finishes with every complete capsule.

## Plan

From the 2026-12-15 security scan (ANT-2026-W2PPZGPW). The fix plan is in private advisory [GHSA-7vf4-wqwc-5jfr](https://github.com/moq-dev/web-transport/security/advisories/GHSA-7vf4-wqwc-5jfr). Keep its details out of the PR, commits, and test comments until it publishes.

Bump `web-transport-proto`, and test the behavior through moq-tokio's session. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-W2PPZGPW.
```

## Waiting

- moq-dev/web-transport: a `web-transport-proto` release after 0.7.0 closes [moq-dev/web-transport#702](https://github.com/moq-dev/web-transport/issues/702). Check: that issue is closed and crates.io lists the version.
