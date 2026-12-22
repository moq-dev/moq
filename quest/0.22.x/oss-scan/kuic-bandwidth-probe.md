# [S] Search only original packets for a bandwidth probe source

## Goal

Finding a bandwidth probe source never crosses duplicates it already sent.

## Plan

From the 2026-12-15 security scan (ANT-2026-G7PLLQ0C).

`sources` (`rs/kuic/src/connection/bandwidth_probe.rs`) ranges over every in-flight packet and then filters out probe duplicates, even when the inflight check would block the probe anyway. Keep an ordered index of in-flight originals carrying STREAM data, and check inflight first. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-G7PLLQ0C.
```

## Related

- [Probe target option](/quest/0.23/kuic-probe-target-option.md)
