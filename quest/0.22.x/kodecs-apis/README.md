# [XS] Audit leftover kodecs workarounds after adopting the redesigned APIs

## Goal

Every crate in `moq-dev/moq` that consumes the redesigned `moq-dev/kodecs` crates planned in [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) uses their safe APIs with no leftover compatibility wrappers, raw driver structs, `unsafe` ioctl/CUDA workarounds, or stale comments, and no `kodecs` crate type leaks into MoQ's public API.

Non-goals: adding new media features, changing MoQ's public API or wire formats, or duplicating the existing PipeWire port and RTMP event-name quests.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` on [moq-dev/moq#13220](https://github.com/moq-dev/moq/issues/13220)): ✅ update existing PipeWire/RTMP/SRT quest waits immediately and create this epic with six independent per-crate adoption quests plus this `[XS]` closing audit quest that owns `## Closes` for `#13220` (rejected: one combined quest; only fixing waits without planning the epic).

Amended 2026-12-23 (maintainer, `/quest-import` on [moq-dev/moq#13292](https://github.com/moq-dev/moq/issues/13292)): ✅ added `nvdec.md` to migrate `moq-video`'s NVDEC backend onto `kodecs_nvenc::decode::Decoder` (`kodecs-nvenc` 0.6.0) and dropped the NVDEC `kodecs_*::sys` exemption below.

### Closing audit (once all child quests have merged)

1. Search `rs/moq-srt`, `rs/moq-rtmp`, `rs/moq-video`, and `rs/moq-transcode` for any leftover workarounds against the redesigned `kodecs-*` crates adopted by this epic (`kodecs_*::sys`, raw kernel V4L2 ioctls, `libcuda` probing, `on_peer_idle_timeout` aborts, manual keyframe scans, `va_profile` / `offered()` probes, or stale comments referencing the pre-redesign APIs). Also check `moq-video` and `moq-audio` PipeWire if those independent ports have already landed (they stay under `## Related` rather than `## Required` because an epic README's `## Required` gates every child quest in this directory).
2. Confirm no `kodecs-*` types appear in any `pub` signature across MoQ crates (already zero on `origin/main` as of 2026-12-22).
3. Clean up any tiny leftover comments or dead helper code inline, or file targeted follow-up issues if anything nontrivial remains.

Public API: none. Wire: none.

## Closes

- [#13220](https://github.com/moq-dev/moq/issues/13220)

## Related

- [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) - upstream plan for the redesigned kodecs crate APIs
- [moq-video's PipeWire on kodecs](/quest/parked/video-pipewire-kodecs.md) - adopts redesigned `kodecs-pipewire` for video capture
- [Linux audio off cpal](/quest/parked/cpal-alsa-runtime.md) - adopts redesigned `kodecs-pipewire` for Linux audio
- [Take kodecs-rtmp events without names](/quest/parked/rtmp-names-bump.md) - adopts `kodecs-rtmp`'s event-name and exact-metadata release
- [Coarsen moq-srt playback pacing and send with GSO](/quest/0.24/srt-playback-pacing-and-gso.md) - waits on `moq-dev/kodecs#448`
