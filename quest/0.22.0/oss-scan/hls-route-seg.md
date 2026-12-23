# [XS] Parse HLS playlists under a path ending in seg

## Goal

`master.m3u8` and `manifest.mpd` always name the whole path before them as the broadcast.

## Plan

From the 2026-12-15 security scan (ANT-2026-ZPXMZQDT), an ordinary bug. `Route::parse` (`rs/moq-hls/src/export/route.rs`) picks a segment's two-part tail whenever the parent directory is `seg`. Match those two names first. [#12405](https://github.com/moq-dev/moq/pull/12405) edits this file.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-ZPXMZQDT.
```
