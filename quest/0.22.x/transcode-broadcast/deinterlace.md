# [M] Auto-deinterlace interlaced broadcast sources in moq-video and moq-transcode

## Goal

`moq-video` and `moq-transcode` detect interlaced video sources (from the `hang` catalog `interlaced` field and bitstream/decoder metadata) and deinterlace them into progressive output rungs automatically (configurable via `Config.deinterlace`), publishing progressive renditions with accurate timestamps and framerate so 1080i broadcast MPEG-TS/SRT feeds play cleanly on web and mobile players. Non-goals: encoding interlaced output, inverse telecine (3:2 pulldown removal), or HDR tone-mapping.

## Plan

- Add deinterlacing support in `rs/moq-video`: enable hardware decoder deinterlacing where the backend exposes it (NVDEC, VA-API, VideoToolbox, Media Foundation) and provide a deterministic progressive bob/weave filter in `moq-video::resize` for decoded CPU or hardware surfaces that arrive combed.
- Add an additive `pub deinterlace: Deinterlace` enum (`Auto` default, `Off`, `Always`) on `#[non_exhaustive]` `moq_transcode::Config` and matching CLI flag on `moq transcode`.
- When `Auto` sees an interlaced source rendition, deinterlace before scaling/encoding, omit `interlaced: true` on the derived rung's catalog entry, and keep PTS and GOP boundaries aligned with the source groups.
- Add fixture tests using an interlaced 1080i H.264 sample verifying progressive output catalog metadata, frame timestamps, and absence of combing artifacts.

Public API: additive deinterlace config in `rs/moq-video` and `rs/moq-transcode`, plus additive `moq transcode` CLI flag. Wire: none.
