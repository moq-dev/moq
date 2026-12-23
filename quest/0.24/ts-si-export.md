# [S] Refuse MPEG-TS SI tables that can't be carried

## Goal

A catalog whose SI tables don't fit the bandwidth the export gives them is refused, including any table with a zero repetition interval.

## Plan

From the 2026-12-15 security scan (ANT-2026-MUZ33F88, JFE6GUSC).

`validate` (`rs/moq-mux/src/container/ts/catalog.rs`) checks PIDs but neither the number of tables nor their intervals. Export repeats a table at half its declared interval, and a snapshot can take several packets, so the sum of each table's packets at that rate must fit `Buffer::SYSTEM`'s 1 Mb/s. The catalog names tracks, not sizes: check one packet per table when it arrives, then the real count as each snapshot does. The draft already requires refusing rather than truncating. Then delete the zero-interval handling in `ts/export.rs` and its test, and say in `drafts/draft-lcurley-moq-mpegts.md` that an interval is at least 1. Public API: none. Wire: a catalog declaring interval 0 is now refused.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-MUZ33F88.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-JFE6GUSC.
```
