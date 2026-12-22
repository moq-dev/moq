# [S] Shed compressed groups without inflating them

## Goal

Shedding a received compressed group never inflates what it drops. A plain reader still inside the dropped part gets `Evicted`.

## Plan

From the 2026-12-15 security scan (ANT-2026-EST1D4CC).

Decided 2026-12-22 (maintainer): ✅ evict the lagging reader (rejected: inflating in batches, which still spends CPU and memory on data being discarded).

- `shed_frames` (`rs/moq-net/src/model/group.rs`) inflates up to the shed point, under the group lock, once any plain read has run. Drop it as `shed_all` already does for a received group. A group a local producer is still compressing into keeps its plain copy, as today.
- `Prefetch::fill` (`group/prefetch.rs`) can inflate from the start for a late reader in one poll. Work in batches that yield.
- Update `doc/concept/compression.md`.

Land after [#13068](https://github.com/moq-dev/moq/pull/13068) or rebase onto it. Public API: none. Wire: none. Behavior: a pre-lite-07 or plain reader more than 32 MiB behind is now evicted.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-EST1D4CC.
```
