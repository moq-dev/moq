# [M] Stream stored archive groups at the reader's pace

## Goal

A replay holds one object of a group at a time, and groups over 32 MiB play back.

## Plan

From the 2026-12-15 security scan (ANT-2026-KN3KIPUF, 1O2E9525).

`serve_stored` (`rs/moq-archive/src/consumer/track.rs`) collects a whole group and writes it unpaced, so the cache sheds the start of a large group before it is read, and the reader asks for it again. Use the path open groups already take (`replay_open`, `read_chunk`), which waits on `producer.ready`, and feed the newest group at open the same way.

Validate timestamps as frames are written, abort the group on a bad one, and remember that refusal so it isn't requested again. Test a stored variant of `a_fetch_fills_the_shed_head_of_an_open_group`. Shares files with [archive-loader](/quest/0.22.x/oss-scan/archive-loader.md). Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-KN3KIPUF.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-1O2E9525.
```
