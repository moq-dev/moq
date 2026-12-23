# [XS] Pin an HLS broadcast's segment interval

## Goal

The first `sync.interval` a broadcast is numbered on stays in force, as the hang draft says, so a catalog change never renumbers its renditions.

## Plan

From the 2026-12-15 security scan (ANT-2026-51QJXDW9). `Grid` (`rs/moq-hls/src/export/mod.rs`) pins the interval only when a fallback is configured. Pin it always, keeping the existing warning. Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-51QJXDW9.
```
