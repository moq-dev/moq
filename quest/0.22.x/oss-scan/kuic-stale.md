# [S] Derive kuic staleness from our own settings

## Goal

A peer's idle timeout can speed up probing but never decides when its connection is `Stale`.

## Plan

From the 2026-12-15 security scan (ANT-2026-4WEZFCNM).

`arm_keep_alive` derives the stale deadline from the negotiated idle timeout, which the peer may lower. Derive it from our own ping interval or idle timeout. Damping route updates belongs in `moq-net`, not here. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-4WEZFCNM.
```
