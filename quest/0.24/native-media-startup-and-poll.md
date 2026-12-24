# [S] Remove avoidable startup and poll latency in moq-video, moq-transcode, and moq-audio

## Goal

`moq-video` reuses its probed hardware encoder session (forcing an independent keyframe on the first real frame, and opening a fresh session for backends that cannot guarantee it) instead of unconditionally opening and closing a throwaway session, NVDEC avoids tearing down and recreating `CUvideoparser` on every GOP for 0-reorder streams upstream in `kodecs-nvenc` once [nvdec](/quest/0.22.x/kodecs-apis/nvdec.md) lands (keeping `Decoder::flush` and its loss accounting running at every group end), and `moq-audio`'s capture relay thread wakes via event notification instead of a 1 ms `std::thread::sleep` polling loop.

Non-goals: changing public `moq-video`, `moq-transcode`, or `moq-audio` APIs, changing audio jitter-buffer targets, or changing codec GOP/Opus defaults.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ include low-risk native media startup and polling fixes alongside RTT and transport latency work (rejected: round trips only; revisiting subjective audio jitter-buffer and codec defaults; drop).

Three self-contained internal fixes:
1. **Reuse probed hardware encoder safely (`rs/moq-video/src/encode/producer.rs:196-197`)**: `Producer::open_on` calls `config.probe().await?` (which opens a real hardware encoder session, encodes a gray keyframe, discards its output, and closes it) and immediately calls `Sink::open(&config).await?`. Retain the probed `Sink` only on backends that guarantee the first real frame is emitted as an independent keyframe (IDR/clean-refresh with no reference to the discarded gray probe frame, since the H.264 importer rejects a delta before the first keyframe); keep opening a fresh encoder session on any backend that cannot guarantee an independent first keyframe. Add a regression test verifying the first real encoded frame after probe reuse is an independent keyframe.
2. **Avoid per-GOP NVDEC parser teardown on 0-reorder streams (upstream `kodecs-nvenc` + bump)**: `Feed` (`rs/moq-transcode/src/feed.rs:362,629-637`) must keep calling `decoder.flush().await` at every source group end because `Decoder::flush` (`rs/moq-video/src/decode/decoder.rs:389-392`) is where `backend.undecoded()` folds into `Decoder::lost()` so `decode_group` marks damaged groups `Decoded::Cut`. Once [Adopt kodecs-nvenc 0.6's safe NVDEC decoder in moq-video](/quest/0.22.x/kodecs-apis/nvdec.md) (`0.22.x`) lands, `CUvideoparser` teardown/recreation on `flush()` lives inside `kodecs-nvenc` (`kodecs_nvenc::decode::Decoder::flush`) rather than `rs/moq-video/src/decode/backend/nvdec.rs`. Never reintroduce raw `cuvid` code in `moq-video` or skip `decoder.flush()` in `moq-transcode`; instead teach `kodecs-nvenc`'s `Decoder::flush()` upstream to skip `CUVID_PKT_ENDOFSTREAM` and parser teardown/recreation when no pictures are held (still flushing when reorder > 0 or on discontinuity/geometry change) and bump `kodecs-nvenc` here.
3. **Event-driven audio capture relay (`rs/moq-audio/src/capture/buffer.rs:22, 89-107`)**: Replace `std::thread::sleep(RELAY_POLL_INTERVAL)` (`1 ms`) with a wait-free / non-blocking notification from the real-time audio callback (e.g. `eventfd` / futex / atomic-flag + semaphore or condvar only when RT-safe) to eliminate 0-1 ms capture jitter and idle wakeups.

Public API: none. Wire: none.

## Related

- [Adopt kodecs-nvenc 0.6's safe NVDEC decoder in moq-video](/quest/0.22.x/kodecs-apis/nvdec.md) - moves `CUvideoparser` ownership from `rs/moq-video/src/decode/backend/nvdec.rs` into `kodecs-nvenc` ahead of `0.24`
- [A transcode ladder probes an unseen source shape without stalling its other rungs](/quest/parked/transcode-parallel-open.md) - parallelizes multi-rung probe startup in `moq-transcode`
- [Transcode rungs cold-start without a decoded-frame burst or a blind bounded window](/quest/0.24/transcode-cold-rungs.md) - bounds transcode cold-start decode queue
