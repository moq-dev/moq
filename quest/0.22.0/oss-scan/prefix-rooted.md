# [M] Root a prefix set without copying the root into each member

## Goal

Rooting a grant's prefixes validates the root once, whatever the number of prefixes.

## Plan

From the 2026-12-15 security scan (ANT-2026-Z665I0UL).

`Prefixes::rooted` (`rs/kixel-net/src/path/prefix.rs`) maps the root over every member, in the relay, `moq-auth`'s claims, and `js/net/src/prefix.ts`. Keep the shared root once beside relative members, and compare scopes by rebasing one side. Benchmark over root length and prefix count. Public API: none beyond `Prefixes`' private layout. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-Z665I0UL.
```
