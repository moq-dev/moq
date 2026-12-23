# [S] Keep HLS rendition drops off the feed lock

## Goal

Dropping a rendition never touches the HLS feed lock, so no include change or catalog update can deadlock the exporter.

## Plan

From the 2026-12-15 security scan (ANT-2026-YR9JSMBK, N6WFDVH9). [#12733](https://github.com/moq-dev/moq/pull/12733) fixed the second on `main` by reading the window before the watcher lock, and [backport](/quest/0.22.0/oss-scan/backport.md) ports that.

- `register`, `set_generation`, `cut`, and `fail` (`rs/moq-hls/src/export/renditions.rs`) can drop the last `Arc<Rendition>` while holding the feed, and that drop locks it again. Put `Fanout` behind one `Arc`, and store the key beside each `Weak`.
- Move the immutable `window` out of `Feed`, so reading it takes no lock and its order can't matter again.

Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-YR9JSMBK.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-N6WFDVH9.
```
