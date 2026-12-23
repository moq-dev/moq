# [S] Build an HLS init segment from its first keyframe

## Goal

Building a rendition's init segment keeps no media, and one that failed isn't rebuilt until a newer group exists.

## Plan

From the 2026-12-15 security scan (ANT-2026-9P26JZFQ, EL9JPJ0I), in `rs/moq-hls/src/export/rendition.rs`:

- `InitRead::poll` keeps every decoded frame until the group ends, which an open group may never do. Ask for the init after each frame and keep none.
- `start_init` retries whenever nothing is cached, and `InitBuild::poll` records no failure. Model the run's init as one enum (idle, building, built, refused with its error and the newest group tried), and log when it is recorded.

[delete-hls-dash](/quest/0.23/delete-hls-dash.md) removes the largest fan-out but not either defect. Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-9P26JZFQ.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-EL9JPJ0I.
```
