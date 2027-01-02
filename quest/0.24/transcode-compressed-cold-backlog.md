# [M] Pace moq-transcode cold-start decode from compressed source groups

## Goal

A cold `moq-transcode` start's backlog costs device memory bounded by what the attached rungs actually encode, not a fixed 128-frame decoded-frame queue per source (which currently grows an NVDEC CUDA frame pool to ~1.5 GiB per 4K source).

Non-goals: cold-rung bounded `Start::Time` readiness under `Sessions` budgets (split into parallel [transcode-cold-bounded-window.md](/quest/0.24/transcode-cold-bounded-window.md)); changing `moq-transcode` public APIs or wire formats.

## Plan

Accepted as a trade-off in [moq-dev/moq#9706](https://github.com/moq-dev/moq/pull/9706) (decided 2026-11-26, maintainer) and split 2026-12-28 (`/quest-plan` parallelism audit) out of `[L]` `transcode-cold-rungs.md` so `feed.rs` compressed backlog pacing and `rung.rs` bounded-window readiness land independently in parallel.

- **Decoded cold-start backlog (`rs/moq-transcode/src/feed.rs`, `CAPACITY`):** the shared feed currently queues up to 128 decoded frames per listener so a cold start survives the cached-GOP burst. On NVDEC that grows the CUDA frame pool to about 1.5 GiB per 4K source, and `rs/moq-video/src/frame/pool.rs` keeps dequeued buffers allocated afterwards.
- Keep the backlog as compressed source groups instead, and pace decode by the slowest attached rung's encoder progress, so the decoded queue stays a few frames deep. A genuinely slow rung still skips to the next group rather than stalling the others.
- Verify with a mock-time test covering a 60-frame cached GOP whose decoded frames in flight stay bounded while a slow rung opens its encoder, and measure the frame pool's peak on a 4K NVDEC source before and after (`just rs gpu`), plus `just check`.

Public API / wire: none expected.

## Related

- [Cold transcode rungs serve bounded Start::Time subscriptions under a Sessions budget](/quest/0.24/transcode-cold-bounded-window.md) - parallel `rung.rs` cold-start readiness quest split out of `transcode-cold-rungs.md`
- [Rewrite moq-transcode ladder, warm-session, and pipeline orchestration in native Rattle](/quest/0.24/rattle-media/transcode-core.md) - proves transcode lifecycle in 64-bit Rattle MIR
