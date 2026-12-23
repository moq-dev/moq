# [S] Apply a grant in moq --listen through the relay's code

## Goal

One piece of code turns a grant into origin handles, shared by `moq-relay` and `moq --listen`.

## Plan

From the 2026-12-15 security scan (ANT-2026-BRNRSFEM). The fix plan is in private advisory [GHSA-c3cg-gwvj-m6x4](https://github.com/moq-dev/moq/security/advisories/GHSA-c3cg-gwvj-m6x4). Keep its details out of the PR, commits, and test comments until it publishes.

Also fold in the `moq --listen` real-grant reporting fix from [#12949](https://github.com/moq-dev/moq/issues/12949): ensure publish-only (`import`) and subscribe-only (`export`) listeners advertise empty prefixes for unserved directions and apply the direction-intersected grant via `request.auth().authorize(&grant)` (and keep lease re-checks clamped), without adding `Lease::within` or touching `moq fetch`. Public API: at most an additive `Cluster` method. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-BRNRSFEM.
```
