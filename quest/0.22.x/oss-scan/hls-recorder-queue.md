# [S] Forget retired renditions the HLS recorder never needs

## Goal

A stalled recording holds only renditions that listed a segment, plus the first one that failed.

## Plan

From the 2026-12-15 security scan (ANT-2026-Z1ULTFQJ). `rs/moq-cli/src/hls/record.rs` queues every new identity behind the one being recorded, and only `Slot::begin` pops. When one arrives, drop queued ones that ended cleanly without listing a row. The first one that failed stays queued and still fails the recording when reached, so drop every rendition after it. [hls-pin-interval](/quest/0.22.x/oss-scan/hls-pin-interval.md) removes the cheapest way to create them.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-Z1ULTFQJ.
```
