# [XS] Try and promote broadcast transcoding

## Goal

`moq transcode` on a real 1080i or HEVC broadcast feed with AC-3 audio is tried end to end through `moq export hls` in Safari and `moq export webrtc` in Chrome, the maintainer decides whether to promote it (for example as a post on `moq-dev/moq.dev`), and this quest is removed.

Non-goals: code changes to `moq transcode` or gateways (file any bug found as its own issue), or agents drafting or posting external promotional content.

## Plan

Imported 2026-12-22 from [#13139](https://github.com/moq-dev/moq/issues/13139) (user-facing launch follow-up for Broadcast transcoding upgrades in moq-transcode and [#13123](https://github.com/moq-dev/moq/pull/13123)).

Run `moq transcode` on a real 1080i or HEVC feed with AC-3 audio, played through `moq export hls` in Safari and `moq export webrtc` in Chrome:

- Audio targets are empty by default (`rs/moq-transcode/src/config.rs:61-64`, `rs/moq-cli/src/transcode.rs:236`), so pass `--audio-rung codec=aac --audio-rung codec=opus` so Safari HLS gets AAC (`doc/bin/cli.md:120`) and Chrome WHEP gets Opus.
- For HEVC feeds (needs any hardware decoder, as there is no software H.265 decoder; `rs/moq-video/src/decode/backend/mod.rs:14-15`), add `--codec-fallback --rung size=1080,bitrate=8000000,codec=h264` (plus a 30 fps rung such as `--rung size=720,bitrate=2500000,codec=h264,fps=30` if exercising 60 -> 30 fps). Example: `moq --connect <relay> --broadcast cam.hang transcode --codec-fallback --rung size=1080,bitrate=8000000,codec=h264 --audio-rung codec=aac --audio-rung codec=opus`.
- For 1080i H.264 feeds, an NVIDIA GPU on Linux (NVDEC) is required, because OpenH264, `kodecs-h264`, and VA-API refuse interlaced sources (`rs/moq-transcode/README.md:69-70`, `rs/moq-video/src/decode/backend/openh264.rs:138-141`). Note that the derivative catalog includes the source at the same preference as the default 1080p 6 Mbps rung (`rs/moq-transcode/src/catalog.rs:601-607,776-786`), so pass a progressive 1080p H.264 rung above the source bitrate (allowed by the deinterlacing exemption at `rs/moq-transcode/src/catalog.rs:497-506`), such as `--rung size=1080,bitrate=15000000,codec=h264`, and confirm Chrome WHEP plays the deinterlaced rung rather than the interlaced source.
- Give the gateway the source broadcast's path (`--broadcast cam.hang`) and play `cam.hang/transcode.hang`. `rs/moq-cli/src/hls.rs:285-290` scopes `export hls` to the named broadcast prefix, which blocks relative catalog references back to the source broadcast until [#13057](https://github.com/moq-dev/moq/issues/13057) is fixed.
- Note that Chrome WHEP viewers may notice late audio until [Keep WHEP audio within 125 ms behind video in Chromium](/quest/0.22.0/whep-chromium-av-sync.md) (`#13137`) lands.
- If it works well, decide whether to promote it (for example sharing the command and a short clip or screenshot as a post on `moq-dev/moq.dev`), then delete this quest.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): run `moq --connect <relay> --broadcast cam.hang transcode --audio-rung codec=aac --audio-rung codec=opus` (plus `--codec-fallback --rung size=1080,bitrate=8000000,codec=h264` for HEVC, or a progressive 1080p H.264 rung above the source bitrate for 1080i so WHEP picks the deinterlaced rung) on a real 1080i or HEVC + AC-3 feed through `moq export hls` in Safari and `moq export webrtc` in Chrome (passing the source broadcast path `--broadcast cam.hang` to the gateway and playing `cam.hang/transcode.hang` until [#13057](https://github.com/moq-dev/moq/issues/13057) is fixed), decide whether to promote it (for example as a post on `moq-dev/moq.dev`), and delete this quest once done.

## Closes

- [#13139](https://github.com/moq-dev/moq/issues/13139)

## Related

- [Ignore lingering parent routes without a catalog in TS follower](/quest/0.22.0/ts-follower-lingering-parent.md) - clean exit when exporting a nested transcode broadcast (`#13136`)
- [Keep WHEP audio within 125 ms behind video in Chromium](/quest/0.22.0/whep-chromium-av-sync.md) - Chrome WHEP viewers may notice late sound until fixed (`#13137`)
- [#13057](https://github.com/moq-dev/moq/issues/13057) - requires passing the source path to `export hls` until catalog references resolve outside the served prefix (`rs/moq-cli/src/hls.rs:285-290`)
