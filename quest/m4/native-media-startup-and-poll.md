# [S] Remove avoidable startup and poll latency in moq-video, moq-transcode, and moq-audio

## Goal

`moq-video` reuses its probed hardware encoder session instead of opening and closing a throwaway session before opening the real one, `moq-transcode` / `moq-video` avoids tearing down and recreating NVDEC's `CUvideoparser` on every GOP for 0-reorder streams, and `moq-audio`'s capture relay thread wakes via event notification instead of a 1 ms `std::thread::sleep` polling loop.

Non-goals: changing public `moq-video`, `moq-transcode`, or `moq-audio` APIs, changing audio jitter-buffer targets, or changing codec GOP/Opus defaults.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ include low-risk native media startup and polling fixes alongside RTT and transport latency work (rejected: round trips only; revisiting subjective audio jitter-buffer and codec defaults; drop).

Three self-contained internal fixes:
1. **Reuse probed hardware encoder (`rs/moq-video/src/encode/producer.rs:240-241`)**: `Producer::open_on` calls `config.probe().await?` (which opens a real hardware encoder session and closes it) and immediately calls `Sink::open(&config).await?`. Return or retain the opened `Sink` from the probe path (or probe directly on the session being opened) so hardware encoder startup pays session init once instead of twice.
2. **Avoid per-GOP NVDEC parser teardown on 0-reorder streams (`rs/moq-transcode/src/feed.rs:362`, `rs/moq-video/src/decode/backend/nvdec.rs:281-332`)**: `Feed` calls `decoder.flush().await` at every source group end, and NVDEC's `flush()` destroys and recreates `CUvideoparser` every GOP. When the stream has 0 frame reordering (I/P-only, `ulMaxDisplayDelay == 0`) and no frames are held inside the decoder, skip parser teardown/recreation on clean GOP boundaries (still flushing when reorder > 0 or on discontinuity/geometry change).
3. **Event-driven audio capture relay (`rs/moq-audio/src/capture/buffer.rs:19, 82-100`)**: Replace `std::thread::sleep(RELAY_POLL_INTERVAL)` (`1 ms`) with a wait-free / non-blocking notification from the real-time audio callback (e.g. `eventfd` / futex / atomic-flag + semaphore or condvar only when RT-safe) to eliminate 0-1 ms capture jitter and idle wakeups.

Public API: none. Wire: none.

## Related

- [A transcode ladder probes an unseen source shape without stalling its other rungs](/quest/m5/transcode-parallel-open.md) - parallelizes multi-rung probe startup in `moq-transcode`
- [Transcode rungs cold-start without a decoded-frame burst or a blind bounded window](/quest/m4/transcode-cold-rungs.md) - bounds transcode cold-start decode queue
