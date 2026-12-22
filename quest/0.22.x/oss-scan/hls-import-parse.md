# [M] Read HLS import playlists without materializing them

## Goal

Importing a playlist holds its text plus the segments at or after the import cursor.

## Plan

From the 2026-12-15 security scan (ANT-2026-NH4N6E4K). `rs/moq-hls/src/import.rs` hands up to 16 MiB to `m3u8-rs`, which builds a tag per line and a `MediaSegment` per URI. Iterate over the held text instead. A line-count limit would miss lines heavy with attributes. Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-NH4N6E4K.
```

## Related

- [Gateway startup cleanups](/quest/0.24/gateway-startup-cleanups.md) - rewrites `Import::step`
