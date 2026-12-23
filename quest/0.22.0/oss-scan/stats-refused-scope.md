# [S] Count egress stats only for requests that are served

## Goal

A refused or unroutable request creates no stats row, and a handoff never stops finished rows from being pruned.

## Plan

From the 2026-12-15 security scan (ANT-2026-0Q35O6KD, 0LB3YT8G):

- `rs/moq-net/src/model/origin.rs` opens the egress stats scope before checking the grant or any route. Open it once a route is found, after checking that no stats consumer relies on refused requests having a row.
- `rs/moq-relay/src/cluster.rs` waits on `stats_hold` before `publisher.run()`, the only caller of `Registry::report`. Hold back only the announcement, and keep draining.

Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-0Q35O6KD.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-0LB3YT8G.
```
