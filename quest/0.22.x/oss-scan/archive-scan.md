# [S] Look up archive times and tracks without walking them all

## Goal

A time lookup and a replay wake each cost only the entries they need.

## Plan

From the 2026-12-15 security scan (ANT-2026-QLMSPS24, B3ZT7OIQ), in `rs/moq-archive/src/consumer`:

- `around()` clones every candidate and holds them across store reads. Step to the next older one under the lock after each read.
- `poll` visits every track's fills on every wake, and `refresh` finds a track by a linear name scan. Give each track its own `kio::Tasks` handler, and look names up in the map.

Shares files with [archive-loader](/quest/0.22.x/oss-scan/archive-loader.md). Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-QLMSPS24.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-B3ZT7OIQ.
```
