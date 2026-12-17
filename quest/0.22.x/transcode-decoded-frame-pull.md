# [M] Pull latest decoded video frames from moq-transcode

## Goal

`moq-transcode` exposes an additive pull handle sharing live video decode, driving decode demand without an encoder rung, and skipping stale frames for slow readers without pinning decoder surfaces.

## Plan

Imported 2026-12-15 (maintainer pick). Today a local consumer that wants decoded video frames alongside a transcode ladder must subscribe and run a second decoder.

- Add an opt-in latest-frame pull handle attached on `Transcoder` before `run()` in `rs/moq-transcode/src/lib.rs` (mirroring `Transcoder::active(&self)` -> `active::Consumer`), keeping zero overhead when no pull handle is requested.
- Reuse `feed`'s listener demand accounting (`rs/moq-transcode/src/feed.rs:216-268`) without attaching a buffered `CAPACITY = 128` broadcast receiver: separate decode demand from the broadcast queue and publish each decoded frame directly into an optional latest-frame slot from `pictures()` (`rs/moq-transcode/src/feed.rs:157`). Holding an open pull handle keeps the shared source subscription and video decoder active even when no encoder rung has demand, and dropping the handle releases decode demand when no rungs are active.
- Store only the newest decoded frame in that latest-frame slot, immediately dropping any superseded unread frame when a newer frame arrives so slow readers skip stale frames without stalling the decode loop or pinning up to 128 GPU decoder surface handles (`moq_video::Frame` / `Arc` surfaces).
- Re-attach transparently across source rendition switches and catalog updates, and end cleanly (`None`) when the transcoder finishes or the source broadcast ends.
- Add tests covering: shared decode alongside an active encoder rung (single decoder opened), decode driven solely by the pull handle with zero active rungs, slow reader skipping stale frames with superseded frame handles dropped promptly, and source rendition switches.

Public API: additive pull handle method on `moq_transcode::Transcoder` and consumer type. Wire: none.

## Closes

- [#12001](https://github.com/moq-dev/moq/issues/12001)
