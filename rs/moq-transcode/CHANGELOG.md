# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.12](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.11...moq-transcode-v0.22.12) - 2026-12-26

### Added

- *(video)* warn once when kodecs-h264 encodes slower than real time ([#13088](https://github.com/moq-dev/moq/pull/13088))
- *(audio)* encode AAC-LC and decode HE-AAC in software ([#13004](https://github.com/moq-dev/moq/pull/13004))
- *(video)* encode AV1 through VA-API ([#12846](https://github.com/moq-dev/moq/pull/12846))
- *(transcode)* opt-in decoder pool and warm encoders ([#12845](https://github.com/moq-dev/moq/pull/12845))
- *(publish)* serve JPEG thumbnails on demand from browser capture and moq CLI ([#12707](https://github.com/moq-dev/moq/pull/12707))

### Fixed

- *(net)* deliver every group a reader already holds, however late ([#13741](https://github.com/moq-dev/moq/pull/13741))
- *(transcode)* give live and fetched open-GOP groups the same pictures ([#13904](https://github.com/moq-dev/moq/pull/13904))
- *(video)* tear down the codec thread when an open is cancelled ([#13692](https://github.com/moq-dev/moq/pull/13692))
- *(moq-transcode)* abort transcoded groups that lost a picture ([#13191](https://github.com/moq-dev/moq/pull/13191))
- *(transcode)* reset the decoder after a corrupt group instead of reopening it ([#13086](https://github.com/moq-dev/moq/pull/13086))
- revert unreleased 0.22 audit APIs and internalize cluster reset key ([#13279](https://github.com/moq-dev/moq/pull/13279))
- *(video,cli,docs)* gate kodecs-h264 encode, split import raw, and clean up docs ([#13278](https://github.com/moq-dev/moq/pull/13278))
- *(ci)* repair the Nightly lint, capture, Windows and TSan media jobs ([#13156](https://github.com/moq-dev/moq/pull/13156))
- *(webrtc,hls)* keep FFmpeg WHIP in sync, and test broadcast transcodes end to end ([#13123](https://github.com/moq-dev/moq/pull/13123))
- *(moq-transcode)* warn when a frame rate cap withholds a rung ([#13145](https://github.com/moq-dev/moq/pull/13145))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- Consolidate tests in moq-audio, moq-video, moq-transcode, and moq-gst ([#13932](https://github.com/moq-dev/moq/pull/13932))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- On-demand encoding does not pop between GoPs ([#13566](https://github.com/moq-dev/moq/pull/13566))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- *(moq-video)* note the default software H.264 fallback in the migration guides ([#13107](https://github.com/moq-dev/moq/pull/13107))
- Static Hang catalogs and eager hinted sync.interval in moq-mux and @moq/publish ([#12313](https://github.com/moq-dev/moq/pull/12313))
- Expose decoded source frame and pixel counters on moq_transcode::active ([#12684](https://github.com/moq-dev/moq/pull/12684))

### Added

- `AudioRung::new(Codec::Aac)` targets work on Linux, encoding AAC-LC in software, so browser Opus and broadcast AC-3 and E-AC-3 reach HLS and RTMP there.
- `Rung::codec` encodes a rung in H.265 or H.264 regardless of the source, and a rung not in H.264 is named with a codec suffix (`video/720p-h265`). With `Config::codec_fallback` enabled, every rung in a codec other than the source's is a fallback, including rungs with no codec for H.264: fallbacks may exceed the source bitrate while staying within its size, and share one `preference` tier below the source. A ladder that sets no codec keeps its rungs in the source's tier and under its bitrate, as before.
- `Rung::max_framerate` divides a faster source by the smallest whole number within the cap (60 to 30, 50 to 25 fps), keeping one in that many frames at its source timestamp, in step with the source frame grid, placing each group by its distance from the first frame the rung encoded, with each group opening on its keyframe in place of the next grid frame, and advertises the divided rate. A source with no or a zero `framerate` leaves capped rungs out, as does one whose `sync.interval` is shorter than the frames a capped rung divides by, retiring a published one at once, as does a rate change that leaves a serving rung's divisor wrong; every `active::Rendition` handle for a rung the interval rules out, an older name included, then reads `None` from `framerate`, since its frames never met the cap. `ResolvedRung` reports each rung's `codec` and `framerate`.
- `Transcoder::decoded` hands out a `decoded::Consumer` pull handle on the newest picture of the ladder's shared video decode. Holding one keeps the source subscription and decoder running with no rung encoding (even with no video rung configured, or when the encoder refuses every rung), follows source switches, waits out a finished source track for the next one, skips pictures a slow reader missed instead of queueing them, and ends with the transcoder. A transcoder never asked for one does no work for it.
- `active::Consumer::decoded` provides a cheap-to-clone `active::Decoded` handle with monotonic source frame and pixel counters across shared live, preview, and standalone group-fetch decodes. Fetch decoders keep native source dimensions and let the encoder resize output frames.

### Changed

- Ladders validate bitrate and size order within each codec, so rungs in different codecs may share a bitrate or size.
- Rungs are named past the IDs the derivative passes the source's video and audio through under, renaming a rung that a later source snapshot collides with, so a passthrough rendition is never left out of the derivative catalog.

## [0.22.11](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.10...moq-transcode-v0.22.11) - 2026-12-26

### Other

- updated the following local packages: hang, moq-mux, moq-audio, moq-video

## [0.22.10](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.9...moq-transcode-v0.22.10) - 2026-12-25

### Other

- updated the following local packages: moq-mux, moq-video, moq-audio

## [0.22.9](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.8...moq-transcode-v0.22.9) - 2026-12-24

### Other

- updated the following local packages: moq-net, moq-audio, moq-json, hang, moq-mux, moq-video

## [0.22.8](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.7...moq-transcode-v0.22.8) - 2026-12-24

### Other

- updated the following local packages: kio, moq-net, hang, moq-mux, moq-json, moq-audio, moq-video

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.6...moq-transcode-v0.22.7) - 2026-12-22

### Other

- updated the following local packages: moq-mux, moq-audio, moq-video

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.5...moq-transcode-v0.22.6) - 2026-12-22

### Other

- updated the following local packages: moq-mux, moq-audio, moq-video

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.4...moq-transcode-v0.22.5) - 2026-12-20

### Added

- `Rung::codec` encodes a rung in H.265 or H.264 regardless of the source, and a rung not in H.264 is named with a codec suffix (`video/720p-h265`). With `Config::codec_fallback` enabled, every rung in a codec other than the source's is a fallback, including rungs with no codec for H.264: fallbacks may exceed the source bitrate while staying within its size, and share one `preference` tier below the source. A ladder that sets no codec keeps its rungs in the source's tier and under its bitrate, as before.
- `Rung::max_framerate` divides a faster source by the smallest whole number within the cap (60 to 30, 50 to 25 fps), keeping one in that many frames at its source timestamp, in step with the source frame grid, placing each group by its distance from the first frame the rung encoded, with each group opening on its keyframe in place of the next grid frame, and advertises the divided rate. A source with no or a zero `framerate` leaves capped rungs out, as does one whose `sync.interval` is shorter than the frames a capped rung divides by, retiring a published one at once, as does a rate change that leaves a serving rung's divisor wrong; every `active::Rendition` handle for a rung the interval rules out, an older name included, then reads `None` from `framerate`, since its frames never met the cap. `ResolvedRung` reports each rung's `codec` and `framerate`.
- `Transcoder::decoded` hands out a `decoded::Consumer` pull handle on the newest picture of the ladder's shared video decode. Holding one keeps the source subscription and decoder running with no rung encoding (even with no video rung configured, or when the encoder refuses every rung), follows source switches, waits out a finished source track for the next one, skips pictures a slow reader missed instead of queueing them, and ends with the transcoder. A transcoder never asked for one does no work for it.

### Changed

- Ladders validate bitrate and size order within each codec, so rungs in different codecs may share a bitrate or size.
- Rungs are named past the IDs the derivative passes the source's video and audio through under, renaming a rung that a later source snapshot collides with, so a passthrough rendition is never left out of the derivative catalog.

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.3...moq-transcode-v0.22.4) - 2026-12-13

### Other

- updated the following local packages: moq-net, moq-json, hang, moq-mux, moq-video

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.2...moq-transcode-v0.22.3) - 2026-12-11

### Other

- updated the following local packages: moq-net, moq-json, moq-mux, hang, moq-video

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.1...moq-transcode-v0.22.2) - 2026-12-08

### Other

- updated the following local packages: moq-net, hang, kio, moq-json, moq-mux, moq-video

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-transcode-v0.22.0...moq-transcode-v0.22.1) - 2026-12-07

### Other

- updated the following local packages: moq-mux, moq-video

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.25...moq-transcode-v0.22.0) - 2026-12-06

### Changed

- [**breaking**] `Config` nests each codec's settings by role: `decoder` and `encoder` are `Decoder` and `Encoder`, each holding a `backend` and a `device`, replacing `decoder_device` and `encoder_device`.
- [**breaking**] `ladder::Error` reports bitrates as `moq_net::bandwidth::Rate`, and `active::Update` is `#[non_exhaustive]`.
- `Error` is `Clone`, and `active::Update` is `Clone` and `Debug`.
- [**breaking**] `Config::decoder_device` and `Config::encoder_device`, each a `moq_video::Device` present on every platform and feature set, replace the `cfg`-gated `vaapi`, `v4l2_decoder`, and `v4l2_encoder` paths, and also place NVIDIA work on a chosen GPU.
- `active::Consumer` stops reporting a rendition the ladder retired before it encoded a frame, so a source that keeps resizing no longer grows every cursor.

### Fixed

- Rungs resize frames on their encoder's thread instead of a tokio worker.
- A source flapping between sizes probes each rung shape once rather than opening an encoder on every catalog edit.

## [0.1.25](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.24...moq-transcode-v0.1.25) - 2026-12-01

### Other

- updated the following local packages: moq-video

## [0.1.24](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.23...moq-transcode-v0.1.24) - 2026-11-23

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.23](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.22...moq-transcode-v0.1.23) - 2026-11-11

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.22](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.21...moq-transcode-v0.1.22) - 2026-11-08

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.21](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.20...moq-transcode-v0.1.21) - 2026-11-05

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.20](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.19...moq-transcode-v0.1.20) - 2026-11-03

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.19](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.18...moq-transcode-v0.1.19) - 2026-11-03

### Other

- updated the following local packages: kio, moq-net, moq-mux, hang, moq-video

## [0.1.18](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.17...moq-transcode-v0.1.18) - 2026-10-30

### Other

- updated the following local packages: moq-net, moq-mux, hang, moq-video

## [0.1.17](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.16...moq-transcode-v0.1.17) - 2026-10-28

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.16](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.15...moq-transcode-v0.1.16) - 2026-10-22

### Other

- updated the following local packages: kio, moq-net, moq-mux, hang, moq-video

## [0.1.15](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.14...moq-transcode-v0.1.15) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.14](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.13...moq-transcode-v0.1.14) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.13](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.12...moq-transcode-v0.1.13) - 2026-10-14

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.12](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.11...moq-transcode-v0.1.12) - 2026-10-13

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.11](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.10...moq-transcode-v0.1.11) - 2026-10-11

### Fixed

- *(transcode)* refuse a fetch that starts mid-group ([#4812](https://github.com/moq-dev/moq/pull/4812))

## [0.1.10](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.9...moq-transcode-v0.1.10) - 2026-10-05

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.9](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.8...moq-transcode-v0.1.9) - 2026-10-03

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.8](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.7...moq-transcode-v0.1.8) - 2026-09-30

### Other

- updated the following local packages: kio, moq-net, moq-mux, moq-video, hang

## [0.1.7](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.6...moq-transcode-v0.1.7) - 2026-09-27

### Fixed

- *(egress)* single-rendition egress serves the best rendition ([#4293](https://github.com/moq-dev/moq/pull/4293))

## [0.1.6](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.5...moq-transcode-v0.1.6) - 2026-09-26

### Added

- end a broadcast with close() in every language ([#4031](https://github.com/moq-dev/moq/pull/4031))

## [0.1.5](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.4...moq-transcode-v0.1.5) - 2026-09-26

### Other

- updated the following local packages: moq-net, moq-video, hang, moq-mux

## [0.1.4](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.3...moq-transcode-v0.1.4) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-mux, moq-video, hang

## [0.1.3](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.2...moq-transcode-v0.1.3) - 2026-09-25

### Other

- updated the following local packages: moq-net, hang, moq-mux, moq-video

## [0.1.2](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.1...moq-transcode-v0.1.2) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-mux, hang, moq-video

## [0.1.1](https://github.com/moq-dev/moq/compare/moq-transcode-v0.1.0...moq-transcode-v0.1.1) - 2026-09-24

### Other

- updated the following local packages: moq-net, moq-video, hang, moq-mux

## [0.0.21](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.20...moq-transcode-v0.0.21) - 2026-09-23

### Other

- update Cargo.toml dependencies

## [0.0.20](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.19...moq-transcode-v0.0.20) - 2026-09-23

### Added

- *(video)* fork v4l in-tree with checked-in V4L2 bindings ([#3867](https://github.com/moq-dev/moq/pull/3867))
- *(video)* [**breaking**] type the group configuration and make cut fallible ([#3876](https://github.com/moq-dev/moq/pull/3876))
- preserve video capture timing ([#3849](https://github.com/moq-dev/moq/pull/3849))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(hang)* [**breaking**] unify catalog APIs ([#3813](https://github.com/moq-dev/moq/pull/3813))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(hang)* [**breaking**] one continuous broadcast clock at the catalog root ([#3675](https://github.com/moq-dev/moq/pull/3675))
- [**breaking**] refuse released spellings and drop unused deprecated APIs ([#3719](https://github.com/moq-dev/moq/pull/3719))

### Fixed

- *(video)* [**breaking**] confine synchronous codecs to their thread ([#3837](https://github.com/moq-dev/moq/pull/3837))

### Other

- *(quest)* complete the media release review ([#3878](https://github.com/moq-dev/moq/pull/3878))
- *(video)* [**breaking**] separate decoder output from subscription policy ([#3875](https://github.com/moq-dev/moq/pull/3875))
- Make media backends optional ([#3839](https://github.com/moq-dev/moq/pull/3839))
- *(video)* [**breaking**] type frame conversions ([#3846](https://github.com/moq-dev/moq/pull/3846))
- *(net)* [**breaking**] name path roles without new types ([#3826](https://github.com/moq-dev/moq/pull/3826))
- *(quic)* [**breaking**] keep only the noq backend ([#3811](https://github.com/moq-dev/moq/pull/3811))
- Merge origin/main into dev
- Merge remote-tracking branch 'origin/main' into merge-main-into-dev-20260914

### Changed

- [**breaking**] Forward OpenH264 through the default `openh264` feature and
  remove the deprecated `nvenc` and `nvdec` feature aliases.
- Preserve a source catalog's `archive` entry on the derivative instead of
  synthesizing a timeline for the transcode output.
- [**breaking**] `Config::resize` is `moq_video::resize::Config` with a
  native-or-CPU `output`, replacing the acceleration knob; `moq transcode
  --resize-acceleration` becomes `--frames native|cpu`.
- [**breaking**] Source frame rates are `Option<moq_video::Rate>`, unknown
  when the source catalog carries none.

## [0.0.19](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.18...moq-transcode-v0.0.19) - 2026-09-17

### Other

- updated the following local packages: moq-net, moq-mux, hang, moq-video

## [0.0.18](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.17...moq-transcode-v0.0.18) - 2026-09-13

### Other

- updated the following local packages: kio, moq-net, moq-video, hang, moq-mux

## [0.0.17](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.16...moq-transcode-v0.0.17) - 2026-09-09

### Added

- *(moq-video)* add the VAAPI H.264 decoder and import its pictures zero-copy ([#3331](https://github.com/moq-dev/moq/pull/3331))
- *(moq-transcode)* [**breaking**] validate and order the output ladder ([#3447](https://github.com/moq-dev/moq/pull/3447))
- *(moq-video)* add the V4L2 stateful M2M hardware encoder and decoder ([#3332](https://github.com/moq-dev/moq/pull/3332))
- *(audio,video)* compile the device, render, and VAAPI code by default ([#3353](https://github.com/moq-dev/moq/pull/3353))

### Fixed

- *(moq-net)* a group consumer is one cursor, so an evicted group skips instead of ending the export ([#3515](https://github.com/moq-dev/moq/pull/3515))
- *(transcode)* follow a source resolution change with the ladder ([#3381](https://github.com/moq-dev/moq/pull/3381))
- *(moq-video)* stop openh264 leaking its picture pool, and survive a lost picture ([#3357](https://github.com/moq-dev/moq/pull/3357))

### Other

- *(transcode)* cover retirement while a fetch has not claimed its group ([#3522](https://github.com/moq-dev/moq/pull/3522))
- take every feature that needs a library or libclang at build time off the defaults ([#3464](https://github.com/moq-dev/moq/pull/3464))
- *(transcode)* correct the retirement comments and record what the test covers ([#3460](https://github.com/moq-dev/moq/pull/3460))

## [0.0.16](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.15...moq-transcode-v0.0.16) - 2026-09-02

### Other

- updated the following local packages: moq-net, moq-video, hang, moq-mux

## [0.0.15](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.14...moq-transcode-v0.0.15) - 2026-09-01

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.0.14](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.13...moq-transcode-v0.0.14) - 2026-08-26

### Other

- updated the following local packages: moq-net, moq-mux, moq-video, hang

## [0.0.13](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.12...moq-transcode-v0.0.13) - 2026-08-24

### Other

- updated the following local packages: moq-video

## [0.0.12](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.11...moq-transcode-v0.0.12) - 2026-08-20

### Added

- *(video)* give the bindings the NVIDIA codecs, and warn when Auto falls to software ([#2950](https://github.com/moq-dev/moq/pull/2950))
- *(moq-net)* add Path::relative, replacing moq_transcode::source_reference ([#2906](https://github.com/moq-dev/moq/pull/2906))

## [0.0.11](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.10...moq-transcode-v0.0.11) - 2026-08-14

### Fixed

- *(path)* resolve catalog references like URLs ([#2855](https://github.com/moq-dev/moq/pull/2855))
- *(net)* stop blocking connect on the initial announce set ([#2856](https://github.com/moq-dev/moq/pull/2856))

## [0.0.10](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.9...moq-transcode-v0.0.10) - 2026-08-13

### Added

- *(moq-video)* advertise the catalog rendition before the first keyframe ([#2768](https://github.com/moq-dev/moq/pull/2768))

## [0.0.9](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.8...moq-transcode-v0.0.9) - 2026-08-07

### Other

- updated the following local packages: moq-video

## [0.0.8](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.7...moq-transcode-v0.0.8) - 2026-08-06

### Fixed

- *(libmoq)* unbreak the Linux C link list, and make VAAPI opt-in ([#2669](https://github.com/moq-dev/moq/pull/2669))

## [0.0.7](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.6...moq-transcode-v0.0.7) - 2026-08-05

### Added

- *(bindings)* publish raw video with a native encoder ([#2608](https://github.com/moq-dev/moq/pull/2608))
- *(moq-video)* resize Direct3D11 textures on the GPU ([#2601](https://github.com/moq-dev/moq/pull/2601))

## [0.0.6](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.5...moq-transcode-v0.0.6) - 2026-08-03

### Fixed

- *(moq-video)* keep Media Foundation decoded frames on the GPU, and stop losing frames at group boundaries ([#2584](https://github.com/moq-dev/moq/pull/2584))

## [0.0.5](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.4...moq-transcode-v0.0.5) - 2026-07-29

### Added

- *(moq-video)* render decoded frames on the GPU, and carry color spaces end to end ([#2552](https://github.com/moq-dev/moq/pull/2552))

## [0.0.4](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.3...moq-transcode-v0.0.4) - 2026-07-25

### Other

- *(moq-video)* [**breaking**] one raw Frame type, and carry timestamps through encode ([#2503](https://github.com/moq-dev/moq/pull/2503))

## [0.0.3](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.2...moq-transcode-v0.0.3) - 2026-07-24

### Other

- *(moq-video)* bump moq-vaapi to 0.0.3 (dlopen libva) ([#2465](https://github.com/moq-dev/moq/pull/2465))

## [0.0.2](https://github.com/moq-dev/moq/compare/moq-transcode-v0.0.1...moq-transcode-v0.0.2) - 2026-07-23

### Other

- updated the following local packages: moq-video

## [0.0.1](https://github.com/moq-dev/moq/releases/tag/moq-transcode-v0.0.1) - 2026-07-22

### Added

- *(moq-net)* let finish_at declare a future exclusive end group ([#2219](https://github.com/moq-dev/moq/pull/2219)) ([#2234](https://github.com/moq-dev/moq/pull/2234))
- *(moq-transcode)* decode once per source, GPU resize fanout, and a moq transcode verb ([#2158](https://github.com/moq-dev/moq/pull/2158))
- *(moq-video)* NVDEC hardware decode, zero-copy NVDEC -> NVENC transcode ([#2145](https://github.com/moq-dev/moq/pull/2145))
- moq-transcode, just-in-time transcoding for hang broadcasts (NVENC-capable) ([#2140](https://github.com/moq-dev/moq/pull/2140))

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))
- *(moq-video)* mark the macOS Surface Sync so moq-transcode compiles ([#2225](https://github.com/moq-dev/moq/pull/2225))

### Other

- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
- *(audio)* [**breaking**] align the moq-audio capture/encode surface with moq-video ([#2350](https://github.com/moq-dev/moq/pull/2350))
- *(hang)* [**breaking**] non_exhaustive catalog sections, shared container::track_info, hang draft catch-up ([#2341](https://github.com/moq-dev/moq/pull/2341))
- moq-net + js/net: pre-merge API hardening for moq-lite-05 ([#2170](https://github.com/moq-dev/moq/pull/2170))
- add NVDEC AV1 decode support ([#2178](https://github.com/moq-dev/moq/pull/2178))
- carry moq-video decode timestamps as moq_net::Timestamp ([#2146](https://github.com/moq-dev/moq/pull/2146))

### Added

- Shared live decode: all rungs of a source with live demand now share one
  subscription and one decoder (a broadcast feed of decoded frames), instead of
  each rung decoding the source independently. NVDEC throughput and upstream
  bandwidth now scale with source count, not ladder depth; each rung resizes
  its copy on the GPU (`decode::Frame::resize`) and encodes it in place. Group
  fetches keep their own one-shot pipeline.
- `moq transcode`: the transcoder is now a moq-cli verb (behind the `transcode`
  feature), publishing `<broadcast>/transcode.hang` with a configurable ladder
  (`--rung height:bitrate`) and codec pins (`--encoder`, `--decoder`).

- Initial release: just-in-time live transcoding of hang broadcasts.
  `run(source, output, config)` publishes a derivative catalog (ladder rungs
  strictly below the source, plus relative references to the source renditions)
  and encodes each rung only while it is subscribed or fetched. Output groups
  mirror source group sequence numbers, so specific-group fetches map 1:1 to
  source groups. Encoding via `moq-video` (NVENC/VideoToolbox/Media Foundation
  hardware, openh264 fallback). On an NVIDIA GPU the pipeline is zero-copy:
  NVDEC decodes and scales in hardware and NVENC encodes the CUDA frame in
  place; other decoders scale I420 on the CPU.
- 8-bit 4:2:0 AV1 source renditions are eligible for transcoding when a native
  decoder is available. On Linux with NVDEC, AV1 sources can feed existing
  H.264/H.265 output rungs.
