# [M] Cold transcode rungs serve bounded Start::Time subscriptions under a Sessions budget

## Goal

A cold `moq-transcode` rung serves a bounded `Start::Time` subscription under a `Sessions` budget whenever the source publishes inside that window, without holding an encoder session open on a paused source.

Non-goals: replacing the decoded-frame cold-start backlog queue in `feed.rs` (split into parallel [transcode-compressed-cold-backlog.md](/quest/0.24/transcode-compressed-cold-backlog.md)); changing `moq-transcode` public APIs or wire formats.

## Plan

Accepted as a trade-off in [moq-dev/moq#9706](https://github.com/moq-dev/moq/pull/9706) (decided 2026-11-26, maintainer) and split 2026-12-28 (`/quest-plan` parallelism audit) out of `[L]` `transcode-cold-rungs.md` so `rung.rs` bounded-window readiness and `feed.rs` compressed backlog pacing land independently in parallel.

- **Bounded time window on a cold rung (`rs/moq-transcode/src/rung.rs`, `reaches_live`):** before the feed has seen a source group, only an open range or a `Start::Live` join counts as reaching the live edge. That keeps a paused source from holding the only session in a live encode its own fills then wait behind. With or without a budget, a cold rung whose only request is a bounded `Start::Time` subscription never starts the live path, even when the source publishes inside the window.
- Learn the source's newest group without reserving an encoder (a source subscription or track query that opens no decoder or encoder session), then judge the requested range against that edge.
- Verify with a mock-time test: a bounded `Start::Time` window the source publishes into after a cold start under a 1-session budget starts cleanly without stranding paused sources, plus `just check`.

Public API / wire: none expected.

## Related

- [Pace moq-transcode cold-start decode from compressed source groups](/quest/0.24/transcode-compressed-cold-backlog.md) - parallel `feed.rs` cold-start memory quest split out of `transcode-cold-rungs.md`
- [Rewrite moq-transcode ladder, warm-session, and pipeline orchestration in native Rattle](/quest/0.24/rattle-media/transcode-core.md) - proves transcode lifecycle in 64-bit Rattle MIR
