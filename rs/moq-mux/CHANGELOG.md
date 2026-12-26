# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.12](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.11...moq-mux-v0.22.12) - 2026-12-26

### Added

- *(mux,hang,cli)* replay catalog history in unbounded fMP4, MP4, H.264, and H.265 exports ([#14019](https://github.com/moq-dev/moq/pull/14019))
- *(cli)* read MKV and FLV exports from the start unless --delay is set ([#13972](https://github.com/moq-dev/moq/pull/13972))
- *(hang,srt)* carry SRT ingest link stats in broadcast reports ([#13958](https://github.com/moq-dev/moq/pull/13958))
- *(hls)* play a recording, or any range of it, as VOD ([#13609](https://github.com/moq-dev/moq/pull/13609))
- *(hang,msf)* limit a catalog to 1 MiB and 256 renditions ([#13228](https://github.com/moq-dev/moq/pull/13228))
- *(mux)* size the default export delay from the source and fail empty tracks ([#13364](https://github.com/moq-dev/moq/pull/13364))
- *(hls,webrtc,cli)* resolve cross-broadcast catalog references in HLS and WHEP export ([#13298](https://github.com/moq-dev/moq/pull/13298))
- *(net)* at_or_after moves a clock timestamp past the newest group ([#13097](https://github.com/moq-dev/moq/pull/13097))
- *(net,mux)* bound the live tracks one ingested publisher holds ([#12886](https://github.com/moq-dev/moq/pull/12886))
- *(mux)* declare static jitter, framerate, and bitrate in the first catalog ([#12862](https://github.com/moq-dev/moq/pull/12862))
- *(mux)* publish MSF renditions on a shorter suffix namespace ([#12901](https://github.com/moq-dev/moq/pull/12901))
- *(video)* encode AV1 through VA-API ([#12846](https://github.com/moq-dev/moq/pull/12846))
- *(publish)* adapt bitrate from viewer echo reports ([#12741](https://github.com/moq-dev/moq/pull/12741))
- *(webrtc)* finish WHIP and WHEP imports before detach ([#12756](https://github.com/moq-dev/moq/pull/12756))
- *(watch)* buffer early native playback with bounded lookahead ([#12740](https://github.com/moq-dev/moq/pull/12740))

### Fixed

- *(mux)* cover all catalog jitter rises ([#14281](https://github.com/moq-dev/moq/pull/14281))
- *(mux)* update static catalog fanout benchmark ([#14280](https://github.com/moq-dev/moq/pull/14280))
- *(moq-hls)* limit what includes and playlists list ([#14259](https://github.com/moq-dev/moq/pull/14259))
- *(net)* deliver every group a reader already holds, however late ([#13741](https://github.com/moq-dev/moq/pull/13741))
- *(mux)* don't stall an unbounded export on a live track removed before it wrote a group ([#14167](https://github.com/moq-dev/moq/pull/14167))
- *(mux)* number enhanced-RTMP video multitrack as packet type 6 ([#14174](https://github.com/moq-dev/moq/pull/14174))
- *(video,audio)* disable default features on Apple objc2 bindings ([#14107](https://github.com/moq-dev/moq/pull/14107))
- *(watch,msf,mux)* read MSF catalogs alike in Rust and JavaScript ([#13979](https://github.com/moq-dev/moq/pull/13979))
- *(audio)* start automatic playout at 40 ms and honor short fixed delays for pulled PCM ([#13912](https://github.com/moq-dev/moq/pull/13912))
- refuse malformed auth codes, version lists, fills, and LOC timing ([#13869](https://github.com/moq-dev/moq/pull/13869))
- *(mux)* parse a config record once and hold it to the parameter set limit ([#13746](https://github.com/moq-dev/moq/pull/13746))
- *(mux)* keep at most 64 KiB of parameter sets per track ([#13736](https://github.com/moq-dev/moq/pull/13736))
- *(json)* refuse duplicate keys in every encoder ([#13691](https://github.com/moq-dev/moq/pull/13691))
- *(mux,watch)* start live joins on a whole group that has time to arrive ([#13477](https://github.com/moq-dev/moq/pull/13477))
- *(moq-mux)* keep a constant TS mux rate through light loss and queued tables ([#13448](https://github.com/moq-dev/moq/pull/13448))
- *(net)* answer NOT_FOUND for an unserved path beneath a broadcast ([#13409](https://github.com/moq-dev/moq/pull/13409))
- *(moq-mux)* bound a late muxRate's padding wait on tight-delay TS exports ([#13417](https://github.com/moq-dev/moq/pull/13417))
- *(moq-mux)* start TS exports at once and record variable-rate muxRate as 0 ([#13093](https://github.com/moq-dev/moq/pull/13093))
- revert unreleased 0.22 audit APIs and internalize cluster reset key ([#13279](https://github.com/moq-dev/moq/pull/13279))
- *(moq-mux)* bound TS B-frame decode times when the catalog omits the coded size ([#13390](https://github.com/moq-dev/moq/pull/13390))
- *(mux)* derive exporter reorder bounds without catalog jitter ([#13344](https://github.com/moq-dev/moq/pull/13344))
- *(net)* keep a local publisher's catalog last when shedding live edges ([#13323](https://github.com/moq-dev/moq/pull/13323))
- *(mux)* stream MKV export blocks in unknown-size clusters ([#13317](https://github.com/moq-dev/moq/pull/13317))
- *(mux)* write the display aspect as pasp in fMP4 and MP4 exports ([#13291](https://github.com/moq-dev/moq/pull/13291))
- *(mux)* end a TS export cleanly under a route that serves no catalog ([#13183](https://github.com/moq-dev/moq/pull/13183))
- *(mux)* debounce TS service table retractions ([#13249](https://github.com/moq-dev/moq/pull/13249))
- *(mux)* scan each decode time pair once and bound the frames held ([#13246](https://github.com/moq-dev/moq/pull/13246))
- *(mux)* carry video rotation across MP4, fMP4, and MKV ([#13159](https://github.com/moq-dev/moq/pull/13159))
- *(moq-mux)* refuse a PAT listing more than 253 programs ([#13079](https://github.com/moq-dev/moq/pull/13079))
- *(watch)* ease native video onto higher playout delays ([#12998](https://github.com/moq-dev/moq/pull/12998))
- *(mux)* import MKV video BlockGroups with fields after their Block ([#13087](https://github.com/moq-dev/moq/pull/13087))
- *(mux)* keep language, MKV display size, and MKV audio seek points on export ([#13095](https://github.com/moq-dev/moq/pull/13095))
- *(mux)* continue FLV exports across a codec config change ([#13032](https://github.com/moq-dev/moq/pull/13032))
- *(moq-mux)* declare TS passthrough stitch seams ahead of the replacement ([#12967](https://github.com/moq-dev/moq/pull/12967))
- *(moq-mux)* keep MPEG-TS export PCRs byte-accurate when reads run late in an outage ([#12833](https://github.com/moq-dev/moq/pull/12833))
- *(mux,hls)* time the last frame by its neighbors and name TS as unsupported ([#13039](https://github.com/moq-dev/moq/pull/13039))
- *(moq-mux)* read only the streams a PMT moves between programs ([#13008](https://github.com/moq-dev/moq/pull/13008))
- *(moq-mux)* build the PAT only when it changes ([#12991](https://github.com/moq-dev/moq/pull/12991))
- *(sync)* preserve the video jitter buffer when audio arrives earlier ([#12702](https://github.com/moq-dev/moq/pull/12702))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(mux)* shard black-box tests into four parallel harnesses ([#14213](https://github.com/moq-dev/moq/pull/14213))
- Keep catalog rendition ID and move track on mid-recording decoder changes in Rust importers ([#13992](https://github.com/moq-dev/moq/pull/13992))
- *(mux)* allow a delta sharing a moved keyframe's timestamp to move with it ([#14038](https://github.com/moq-dev/moq/pull/14038))
- Bounded automatic playback delay in Rust and CLI ([#14000](https://github.com/moq-dev/moq/pull/14000))
- check protocol registries against Rust, JS and drafts ([#14012](https://github.com/moq-dev/moq/pull/14012))
- Cap catalog-driven MPEG-TS export padding to a host ceiling ([#13959](https://github.com/moq-dev/moq/pull/13959))
- *(net,mux)* replace num_enum derives with plain conversions ([#13969](https://github.com/moq-dev/moq/pull/13969))
- *(mux)* consolidate the jitter, consumer and catalog producer tests ([#13914](https://github.com/moq-dev/moq/pull/13914))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- *(deps)* Bump the cargo group and port moq-mux to mp4-atom 0.18 ([#13464](https://github.com/moq-dev/moq/pull/13464))
- *(hls,mux,cli)* keep per-rendition work linear in a catalog ([#13326](https://github.com/moq-dev/moq/pull/13326))
- *(mux)* track the jitter buffer's earliest deadline ([#13235](https://github.com/moq-dev/moq/pull/13235))
- Revert unreleased echo bitrate adaptation and deprecate 0.22 .echo APIs ([#13222](https://github.com/moq-dev/moq/pull/13222))
- Serve LL-HLS playlists with blocking reload ([#12733](https://github.com/moq-dev/moq/pull/12733))
- *(srt)* make the slow publisher clock export four times cheaper ([#13003](https://github.com/moq-dev/moq/pull/13003))
- *(mux)* benchmark media path copies and drop the redundant ones in MKV, FLV and LOC ([#12894](https://github.com/moq-dev/moq/pull/12894))
- streamline documentation and add auth, hosting, media, robotics, and framework guides ([#12752](https://github.com/moq-dev/moq/pull/12752))
- Static Hang catalogs and eager hinted sync.interval in moq-mux and @moq/publish ([#12313](https://github.com/moq-dev/moq/pull/12313))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- *(moq-hls)* fuzz HLS export, and check moq-mux exporter timestamp ticks ([#12720](https://github.com/moq-dev/moq/pull/12720))
- Benchmark moq-rtmp, moq-srt (on simulated UDP), and moq-rtsp TCP ingest on swole ([#12711](https://github.com/moq-dev/moq/pull/12711))
- *(moq-mux)* check ordered consumer histories on real tracks ([#12721](https://github.com/moq-dev/moq/pull/12721))
- *(rs)* gate explicit panics in six untrusted-input crates ([#12703](https://github.com/moq-dev/moq/pull/12703))
- Never serve different bytes under one HLS segment URL across edges ([#12598](https://github.com/moq-dev/moq/pull/12598))
- Cooperatively stop moq import on Ctrl-C/SIGTERM and finish active tracks ([#12496](https://github.com/moq-dev/moq/pull/12496))
- Expose container::Producer::reconfigure publicly in moq-mux ([#12672](https://github.com/moq-dev/moq/pull/12672))

### Added

- `container::mp4::Export::with_window(start..end)` limits playback of a finished or repaired recording to a range of broadcast timestamps. The file retains decoder references outside the range. Set the window before recording starts. An empty or late window returns `isobmff::Error::InvalidWindow`.
- `estimate::Target` measures playout delay from frame arrivals in `Mode::Auto` or holds an exact delay in `Mode::Fixed`. A replacement track can inherit the same path’s delay history.
- `container::mp4::Reader` indexes a regular or fragmented MP4 through a `Read + Seek`: each audio and video `Track` lists its catalog entry (`Config`), timescale, and `Sample`s with their file offset, size, presentation and decode times, duration, and keyframe flag, after the track's edit list, and `Reader::read` fetches one sample. An edit's end keeps the B-frames that present before it, with the pictures past the end they decode against. A caller can seek, loop, and pace a file from it. Each sample must lie within one `mdat`, and the sample tables must agree on the sample count and name the track's one sample description (an index of 0 is taken as it, as the fMP4 import takes it). Sample counts are checked against the file's length, so the index grows linearly with the file, a `moov` may hold 128 MiB, and repeated `udta` and `meta` boxes that mp4-atom refuses are skipped. A track that is neither audio nor video, in a codec moq-mux doesn't carry, whose sample entry the catalog can't describe (several sample descriptions, a cubemap projection), or whose media lies in another file is left out and listed by `Reader::skipped` as a `Skipped` with its handler, codec, and error.
- `container::mp4::Import` and `import::ContainerFormat::Mp4` (`"mp4"`) publish an MP4 fed in chunks, as the fMP4 import does a fragmented one, with the tracks, samples, and times `Reader` indexes: a regular file with its `moov` first or last, and a fragmented one, whether its `moov` lists samples too (ffmpeg's `frag_keyframe` without `empty_moov`) or none, and whether its fragments count their data offsets from the `moof` or from the file's start. A track `Reader` skips is skipped, and the file is refused only when every track is. The import walks the `moov`'s sample tables as it publishes rather than indexing them, so a long constant-bitrate file, whose one-size table lists far more samples than its `moov` has bytes, streams as `Reader` indexes it. The clock anchors when the first sample is ready to publish, not when the `moov` arrives. Audio groups open at the first video track's keyframes, wherever the file stores them, and each second without a keyframe to follow. New `isobmff::Error` variants `MoovTooLarge`, `BoxPastEnd`, `InvalidSampleTable`, `TooManyFileSamples`, `SampleOutsideMedia`, and `ExternalData` report what the reader and the import refuse or skip. The import alone holds up to 64 MiB of media ahead of a `moov` that comes last, and refuses more with `MediaBeforeMoov`, and refuses fragmented audio that resumes behind the video keyframes it keeps with `AudioBehindKeyframes`. Dropping it before `finish` leaves its tracks unfinished, as the other importers do.
- `catalog::Producer::sent` returns one media track's counters, as `stats` reports them, without building the map of every track.
- `json::Subscribing` builds a `json::Consumer` without the `async` feature: `Subscribing::from_track` and `Subscribing::from_entry` are the poll counterparts of `Consumer::from_track` and `Entry::subscribe`, resolving through `poll_ok` or as a `kio::Task`. An unsupported mode or escaping `broadcast` reference is refused at construction.
- `container::isobmff::{Error, Result}` name the error fragmented MP4, CMAF, and regular MP4 share. `container::fmp4::{Error, Result}` re-export them, so existing code is unchanged.
- `catalog::History` reads every catalog update in force over a span of a broadcast's timeline, so recorded media can be read under the config it was published with.

### Changed

- A TS export no longer waits up to two seconds for `mpegts.muxRate` before it subscribes, which lost the start of a fresh import and delayed every join of a variable-rate source. It starts unpadded and pads once the catalog records a rate, and a delay too short to send audio ahead at that rate, or for the video's HRD, leaves it unpadded with a warning instead of failing the export. MP2, AC-3 or E-AC-3 alone pads without sending audio further ahead when the rate has room for it. A stitched replacement likewise pads once its own catalog records a rate, so a restarted import's starts unpadded. `with_mux_rate` pads from the first byte, across replacements.
- A TS import or passthrough records `mpegts.muxRate` as `0` once it measures a variable rate, and leaves it absent only until then.
- The catalog refuses the edit that would take it past 256 renditions, 256 includes, or 1 MiB of JSON, the most readers accept, so an import that declares more fails, and `Guard::commit` refuses one even while the initial publish is withheld. A `reconfigure` to a new track replaces the old one's entry in the same catalog update.
- MKV and MPEG-TS export cost per frame no longer grows with the length of rendition names, and the jitter buffer's byte budget no longer counts them.
- MKV import accepts a video `Block` followed by other `BlockGroup` fields, as `ffmpeg -c copy` writes variable-frame-rate video. It holds the block, at most 32 MiB, until its group ends, and refuses a larger one with the new `mkv::Error::HeldBlockTooLarge`. `mkv::Error::TrailingReference` is no longer returned and is deprecated.
- The MSF catalog lists a rendition whose `broadcast` is a shorter suffix of the catalog's path, such as `composition` from `composition/composition`, instead of leaving it out. Readers before `moq-mux` 0.22.5 and `@moq/watch` 0.22.1 play such a track from the catalog's own broadcast, so upgrade players first.
- A legacy, LOC, or raw AC-3 or E-AC-3 track's frames state their duration from each syncframe header, as FLV import already did, so a decoder that releases two periods together no longer stretches the second one's timing.

### Fixed

- `mkv::Export` and `flv::Export` given `Delay::default().with_max(None)` interleave their tracks in decode order when one arrives behind another, as video does behind audio over a relay, instead of writing each frame as it arrives. A track waits for the others up to a 32 MiB buffer.
- A TS import or passthrough that loses a datagram within its two-second measurement keeps `mpegts.muxRate` at the source's constant rate, instead of recording it as variable (`0`).

## [0.22.11](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.10...moq-mux-v0.22.11) - 2026-12-26

### Fixed

- *(moq-hls)* limit catalogs, and what includes and playlists list

## [0.22.10](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.9...moq-mux-v0.22.10) - 2026-12-25

### Fixed

- *(mux)* parse a config record once and hold it to the parameter set limit
- *(mux)* keep at most 64 KiB of parameter sets per track

## [0.22.9](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.8...moq-mux-v0.22.9) - 2026-12-24

### Other

- updated the following local packages: moq-net, moq-json, hang

## [0.22.8](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.7...moq-mux-v0.22.8) - 2026-12-24

### Fixed

- *(moq-mux)* refuse a PAT listing more than 253 programs ([#13079](https://github.com/moq-dev/moq/pull/13079))

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.6...moq-mux-v0.22.7) - 2026-12-22

### Fixed

- *(moq-mux)* read only the streams a PMT moves between programs

### Other

- Merge pull request #13021 from moq-dev/fix/ts-program-counts-release
- *(moq-mux)* say what an SI merge still walks

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.5...moq-mux-v0.22.6) - 2026-12-22

### Fixed

- *(moq-mux)* refuse a PAT again whenever it repeats
- *(moq-mux)* build the PAT only when it changes
- *(moq-mux)* merge a late SI section into its table in place

### Other

- *(moq-mux)* satisfy clippy in the table cost tests

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.4...moq-mux-v0.22.5) - 2026-12-20

### Added

- `container::mp4::Export::with_window(start..end)` limits playback of a finished or repaired recording to a range of broadcast timestamps. The file retains decoder references outside the range. Set the window before recording starts. An empty or late window returns `isobmff::Error::InvalidWindow`.
- `estimate::Target` measures playout delay from frame arrivals in `Mode::Auto` or holds an exact delay in `Mode::Fixed`. A replacement track can inherit the same path’s delay history.
- `container::mp4::Reader` indexes a regular or fragmented MP4 through a `Read + Seek`: each audio and video `Track` lists its catalog entry (`Config`), timescale, and `Sample`s with their file offset, size, presentation and decode times, duration, and keyframe flag, after the track's edit list, and `Reader::read` fetches one sample. An edit's end keeps the B-frames that present before it, with the pictures past the end they decode against. A caller can seek, loop, and pace a file from it. Each sample must lie within one `mdat`, and the sample tables must agree on the sample count and name the track's one sample description (an index of 0 is taken as it, as the fMP4 import takes it). Sample counts are checked against the file's length, so the index grows linearly with the file, a `moov` may hold 128 MiB, and repeated `udta` and `meta` boxes that mp4-atom refuses are skipped. A track that is neither audio nor video, in a codec moq-mux doesn't carry, whose sample entry the catalog can't describe (several sample descriptions, a cubemap projection), or whose media lies in another file is left out and listed by `Reader::skipped` as a `Skipped` with its handler, codec, and error.
- `container::mp4::Import` and `import::ContainerFormat::Mp4` (`"mp4"`) publish an MP4 fed in chunks, as the fMP4 import does a fragmented one, with the tracks, samples, and times `Reader` indexes: a regular file with its `moov` first or last, and a fragmented one, whether its `moov` lists samples too (ffmpeg's `frag_keyframe` without `empty_moov`) or none, and whether its fragments count their data offsets from the `moof` or from the file's start. A track `Reader` skips is skipped, and the file is refused only when every track is. The import walks the `moov`'s sample tables as it publishes rather than indexing them, so a long constant-bitrate file, whose one-size table lists far more samples than its `moov` has bytes, streams as `Reader` indexes it. The clock anchors when the first sample is ready to publish, not when the `moov` arrives. Audio groups open at the first video track's keyframes, wherever the file stores them, and each second without a keyframe to follow. New `isobmff::Error` variants `MoovTooLarge`, `BoxPastEnd`, `InvalidSampleTable`, `TooManyFileSamples`, `SampleOutsideMedia`, and `ExternalData` report what the reader and the import refuse or skip. The import alone holds up to 64 MiB of media ahead of a `moov` that comes last, and refuses more with `MediaBeforeMoov`, and refuses fragmented audio that resumes behind the video keyframes it keeps with `AudioBehindKeyframes`. Dropping it before `finish` leaves its tracks unfinished, as the other importers do.
- `catalog::Producer::sent` returns one media track's counters, as `stats` reports them, without building the map of every track.
- `json::Subscribing` builds a `json::Consumer` without the `async` feature: `Subscribing::from_track` and `Subscribing::from_entry` are the poll counterparts of `Consumer::from_track` and `Entry::subscribe`, resolving through `poll_ok` or as a `kio::Task`. An unsupported mode or escaping `broadcast` reference is refused at construction.
- `container::isobmff::{Error, Result}` name the error fragmented MP4, CMAF, and regular MP4 share. `container::fmp4::{Error, Result}` re-export them, so existing code is unchanged.

### Changed

- A legacy, LOC, or raw AC-3 or E-AC-3 track's frames state their duration from each syncframe header, as FLV import already did, so a decoder that releases two periods together no longer stretches the second one's timing.

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.3...moq-mux-v0.22.4) - 2026-12-13

### Other

- updated the following local packages: moq-net, moq-json, hang

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.2...moq-mux-v0.22.3) - 2026-12-11

### Added

- *(net)* cap compressed frames like plain ones and inflate as a bounded stream ([#10884](https://github.com/moq-dev/moq/pull/10884))

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.1...moq-mux-v0.22.2) - 2026-12-08

### Other

- updated the following local packages: moq-net, hang, kio, moq-json

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-mux-v0.22.0...moq-mux-v0.22.1) - 2026-12-07

### Fixed

- *(mux)* seed the fuzz module from fixtures inside the crate

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.25...moq-mux-v0.22.0) - 2026-12-06

### Added

- `Binding::subscribe` and `Binding::open` open a request on the bound broadcast and return the result with the broadcast that answered. Use them instead of `poll_broadcast` followed by `broadcast.track(name)`: on a path a cold on-demand claim answered through a session, they follow the claim onto the job that took the path over rather than failing `Unroutable` ([#10521](https://github.com/moq-dev/moq/issues/10521)). `subscribe` registers its track subscription at once, and `open` takes a closure on `&moq_net::broadcast::Consumer` returning a `kio::Task` for any other request (metadata, datagrams, fetches, or custom queries). Each returns an owned `kio::Pending` of a `binding::Open`, so dropping it releases the demand. `Binding` is now `Clone`.
- `Binding::poll_closed` (and `Source::closed` with the `async` feature) waits until the bound broadcast ends, following it onto another identity that took its path over while the source holds it provisionally.
- `Source::pinned` holds a given broadcast for good, for one requested by identity or handed out by a follower, and `Source::settle` holds the current one for good and returns it.
- `sync::Consumer::poll_changed` (and `changed` with the `async` feature) waits until the playout schedule differs from a `sync::Schedule` read earlier with `Consumer::schedule`, and returns the new one. It resolves on a re-pinned reference, a moved delay, a lost anchor, or a producer reset onto a clock that schedules differently, and stays parked through anything that moves no due time. A presenter asleep on a picture's due time can wake and re-schedule instead of polling. `Schedule::due` and `Schedule::delay` read the snapshot it waits on.
- MP4 and Matroska import fill a video rendition's `projection` and `stereo` from Spherical Video V2's `sv3d`/`st3d` boxes and Matroska's `Projection`/`StereoMode`, and Opus channel mapping family 2 (raw Opus, Matroska, and other OpusHead sources) imports with `layout: "ambisonic"`. What the catalog cannot describe is refused with `fmp4::Error::UnsupportedSpatial`, `mkv::Error::UnsupportedSpatial`, or `opus::Error::UnsupportedChannelCount`: a cubemap or mesh projection, a nonzero pose, uncentred or vertically cropped equirectangular bounds, a stereo packing other than mono, left-right, or top-bottom with the left eye first, and family 2 at zeroth order or with RFC 8486's non-diegetic stereo pair.
- fMP4 carries surround Opus: a `dOps` channel mapping table (family 1, 2, or 255) imports into the OpusHead description, and an exported `dOps` writes the description's table back instead of refusing it with `opus::Error::UnsupportedMappingFamily`. Family 3, whose OpusHead carries a demixing matrix rather than a table, is still refused both ways.
- fMP4 export of a headless Opus rendition (no description) with 3 to 8 channels and no `layout` writes a family 1 `dOps` in Vorbis channel order, as TS import assumes, instead of refusing it with `opus::Error::UnsupportedChannelCount`.
- `container::mp4::Chapter` and a `chapters` argument to `container::mp4::Export::finish` and `container::mp4::repair` write chapters into a finished MP4, both as Nero's `chpl` box and as a QuickTime chapter text track that the first track references. A chapter is a `Timestamp` on the recorded broadcast's timeline and a title; one before the first sample or after the last is dropped, and more than 255 chapters or a title over 255 bytes is refused with `fmp4::Error::TooManyChapters` or `fmp4::Error::ChapterTitleTooLong`. The limits count the chapters written, not those dropped. A text track counts milliseconds, or a coarser unit for a chapter over 24 days. `finish(&[])` writes no chapters, while `repair(.., &[])` keeps the chapters a finished file already lists (it finishes one whose chapters or trailer are damaged without them), so only `repair(.., chapters)` replaces them.
- `container::mp4::Export::stop` ends a recording before the broadcast does: `next` still returns the fragment each track was buffering, then `None`, so `finish` indexes it.
- `container::fmp4::Muxer::picture_size` reads the picture size a group's keyframe declares in band, so a fetch-on-demand consumer can tell which side of an in-band resize a group falls on.
- `container::Consumer::arrival` reports when the frame the latest read returned landed in this node's cache, so a decoder downstream can tell network delay from its own.

### Changed

- `Source::new` holds a broadcast for good once a track answers on it. Until then, a track failing on it, or the broadcast closing, requests the path again and moves the source onto the answer when another identity serves it, holding that one for good, otherwise reporting the track's own failure. A path hands off at most once, so a close never asks a claim for a job again. The catalog, `subscribe_track`, the container exports, JSON entries, and the `Binding` openers all hand off this way, so a reader resolving a cold on-demand path reads the claim's job. Nothing was read from the broadcast left behind, so no output splices two identities. `Binding::poll_broadcast` and `Source::resolve` hand out the broadcast held at the time without settling it. A snapshot JSON entry's `subscribe` now waits for its track to answer.
- `codec::opus::Mapping::new` and `codec::opus::Config::parse` refuse channel mapping family 3 with `opus::Error::UnsupportedMappingFamily(3)` for every OpusHead source (raw Opus, Matroska, MSF, GStreamer caps), rather than reading its RFC 8486 demixing matrix as a channel table.
- [**breaking**] `catalog::hang::Container` is now `catalog::hang::Wire`, and `import::Container` is now `import::Demuxer`, so `hang::catalog::Container` and the `container::Container` trait are the only types named `Container`.
- [**breaking**] `container::Read::Gap::duration` and `container::Producer::reorder` take a `std::time::Duration` rather than a `Timestamp` used as a span, as do `codec::h264::Import::observe_reorder` and `codec::h265::Import::observe_reorder`. `container::Frame::duration` stays a `Timestamp`, since fMP4 writes it back at the track's own timescale and needs it exact.
- `codec::legacy` is public, so `Error::Legacy` wraps a nameable `codec::legacy::Error`.
- [**breaking**] A `catalog::Reserved` only gates the catalog: it no longer carries a `Timebase`, and `Timebase::reserve` is gone. A container importer (`fmp4::Import`, `ts::Import`, `ts::Passthrough`, `flv::Import`, `mkv::Import`) shifts through a fresh `catalog.timebase()` unless handed a shared one with `with_timebase`, and `import::ContainerInit` carries one in its `timebase` field (`with_timebase`), so it is now generic over the catalog extension (`ContainerInit<E>`, defaulting to `()`) and no longer `PartialEq`. Replace `Import::new(broadcast, timebase.reserve())` with `Import::new(broadcast, catalog.reserve()).with_timebase(timebase)`.
- `Timebase::shift` is public, so an ingest on a timeline of its own (RTSP, WebRTC, GStreamer) shifts its timestamps onto the catalog's clock at its boundary, while codec importers keep writing theirs verbatim.
- An H.264 MP4 or fMP4 sample entry's catalog size comes from its SPS, which says what the decoder outputs, as the Annex-B import's does, and from the entry's width and height only when no SPS parses. A file can declare 640x359 in its entry for pictures its SPS codes as 640x360. An `avc3` entry, whose picture resizes in band, keeps its size as the ceiling unless the SPS exceeds it, and an SPS whose crop leaves no picture no longer parses.
- A TS import's catalog goes out with the first media instead of waiting two seconds to measure `mpegts.muxRate`, which arrives as a catalog update once a PCR window measures it. An export with no `with_mux_rate` waits up to one window for it before it subscribes the tracks, so a padded export still starts padded; a variable-rate source costs it that one wait.
- [**breaking**] Declare per-track archive durations from GOP hints or the first completed record.
- [**breaking**] Update the re-exported `mp4_atom` to 0.17, whose `Trun.entries` is now `Trun.samples`: a run without per-sample fields decodes as a count, so a moof of field-less runs no longer materializes an entry per sample before import refuses it. Read entries with `trun.samples.iter()` and build them with `samples: entries.into()`. `TrunEntry::cts` widens to `i64` (a version 0 offset is unsigned), `EsDescriptor` gains its optional fields, and `Dref.urls` becomes typed `entries`. `Dops` gains `channel_mapping: Option<OpusChannelMapping>` (`None` for family 0).
- Parses H.264 with kodecs-h264 0.3, now MIT OR Apache-2.0, and H.265 with kodecs-h265 0.2. MPEG-TS import now updates the H.264 timing parser in place and reads only parameter sets and slice headers to derive picture order. A damaged SEI header no longer disrupts picture timing ([#10499](https://github.com/moq-dev/moq/pull/10499)).

### Fixed

- A `moof` declares at most one sample per byte of its metadata past 4,096, besides `fmp4::MAX_FRAGMENT_SAMPLES`, or it is refused with `Error::TooManySamples` before planning. A run without per-sample fields stores only a count, so a 104-byte `moof` could plan 65,792 samples (7 MB) before any payload arrived; every run with per-sample fields already pays at least 4 bytes a sample.
- Received CMAF init segments and fragments use the importer's metadata and sample limits before mp4-atom parses any box, including discarded known types and the children it keeps from spatial sample-entry boxes. MSF catalog derivation and regular MP4 recording share the checks; zero-byte entry counts cannot amplify a small input.
- fMP4 import bounds what a `moov` or `moof` costs to parse and plan: a body over `fmp4::MAX_METADATA_BYTES` (2 MiB) is refused at its header, since parsing expands it up to tenfold, a `moof` of more than `fmp4::MAX_FRAGMENT_SAMPLES` (now 131,072) samples is refused before planning, and a `moov` of more than `fmp4::MAX_TRACKS` (256) tracks with `Error::TooManyTracks` before any is created. `fmp4::MAX_HELD_BYTES` (32 MiB) now bounds only a text sample. A 116-byte `moof` no longer plans 584 MB.
- Declaring a catalog rendition costs the same however many the catalog already holds: it is checked on its own rather than by cloning and serializing the whole catalog, which made N tracks cost N².
- `container::Consumer` no longer plays a backlog that landed before its first read from the oldest group: until the first item, the start moves past each group whose first frame trails the newest content by more than the max delay plus the warmup, as `@moq/hang`'s consumer does, keeping the group covering the live edge less `Delay::min` and the warmup. A join starts at the same group in Rust and the browser. Once reading begins, only a blocking group is skipped, as before.
- fMP4 import applies each track's edit list to its frame timestamps and drops the samples before the edit, such as AAC priming, along with the video samples decoding from a dropped sync sample, and a passthrough init no longer carries the `edts`. A consumer that offsets AAC priming itself must stop, or it shifts the track twice. An edit list it can't reduce to one shift (several media edits, or a rate other than 1) is refused with `Error::UnsupportedEditList`.

## [0.10.25](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.24...moq-mux-v0.10.25) - 2026-11-23

### Other

- updated the following local packages: moq-net, hang, moq-msf, moq-json, moq-binary, moq-loc

## [0.10.24](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.23...moq-mux-v0.10.24) - 2026-11-11

### Other

- updated the following local packages: moq-net, moq-json, hang, moq-binary, moq-loc

## [0.10.23](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.22...moq-mux-v0.10.23) - 2026-11-08

### Other

- updated the following local packages: moq-net, moq-json, hang, moq-binary, moq-loc

## [0.10.22](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.21...moq-mux-v0.10.22) - 2026-11-05

### Other

- updated the following local packages: moq-net, moq-json, hang, moq-binary, moq-loc

## [0.10.21](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.20...moq-mux-v0.10.21) - 2026-11-03

### Other

- updated the following local packages: moq-net, moq-json, hang, moq-binary, moq-loc

## [0.10.20](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.19...moq-mux-v0.10.20) - 2026-11-03

### Other

- backport main's benchmark cases to release for the pre-cut pairing

## [0.10.19](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.18...moq-mux-v0.10.19) - 2026-10-30

### Fixed

- *(mux)* preserve Opus timing in fMP4 exports (backport #7118)

## [0.10.18](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.17...moq-mux-v0.10.18) - 2026-10-28

### Fixed

- *(mux)* backport malformed container import checks
- *(moq-mux)* send the H.265 picture aspect, not the pixel aspect (backport #5574)

### Fixed

- Refuse malformed MKV hierarchy, incomplete elements, zero timestamp scales, duplicate or zero track numbers, and block timestamp overflow.
- MKV audio/video tracks and FLV tags with unsupported codecs now fail the import instead of being silently dropped. Transcode or remove unsupported tracks before importing.
- Preserve VP9 keyframe dimensions up to 65536 instead of wrapping them to zero.

## [0.10.17](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.16...moq-mux-v0.10.17) - 2026-10-22

### Other

- backport main's benchmarks to release for before/after runs

## [0.10.16](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.15...moq-mux-v0.10.16) - 2026-10-16

### Other

- updated the following local packages: moq-net, moq-json, hang, moq-binary, moq-loc

## [0.10.15](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.14...moq-mux-v0.10.15) - 2026-10-16

### Other

- updated the following local packages: moq-net, moq-json, hang, moq-binary, moq-loc

## [0.10.14](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.13...moq-mux-v0.10.14) - 2026-10-14

### Fixed

- *(mux)* an unset host clock publishes without a wall mapping ([#5448](https://github.com/moq-dev/moq/pull/5448))

## [0.10.13](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.12...moq-mux-v0.10.13) - 2026-10-13

### Other

- updated the following local packages: moq-net, moq-json, hang, moq-binary, moq-loc

## [0.10.12](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.11...moq-mux-v0.10.12) - 2026-10-11

### Fixed

- *(mux)* keep the last good parameter sets when refusing a TS access unit
- *(mux)* refuse damaged TS units without ending ingest (backport #4733)

### Other

- Merge pull request #5124 from moq-dev/backport/ts-damaged-units
- *(mux)* note the per-PES parameter set rollback, and drop 'refused whole'

## [0.10.11](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.10...moq-mux-v0.10.11) - 2026-10-05

### Other

- updated the following local packages: moq-net, moq-json, hang, moq-binary, moq-loc

## [0.10.10](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.9...moq-mux-v0.10.10) - 2026-10-03

### Added

- *(moq-mux)* per-program SI for a selected TS program ([#4580](https://github.com/moq-dev/moq/pull/4580))
- *(mux)* implement catalog::Stream for Box<S> ([#4677](https://github.com/moq-dev/moq/pull/4677))
- *(mux)* export clock::Anchor and clock::Lane ([#4667](https://github.com/moq-dev/moq/pull/4667))
- *(mux)* report each TS elementary stream's access units at export ([#4577](https://github.com/moq-dev/moq/pull/4577))
- *(moq-mux)* own the TS demux and reassemble PSI across packets ([#4584](https://github.com/moq-dev/moq/pull/4584))

### Fixed

- *(mux)* skip a blocked group by its reach, not its first frame ([#4652](https://github.com/moq-dev/moq/pull/4652))
- *(hls)* an estimated framerate keeps the rendition ([#4641](https://github.com/moq-dev/moq/pull/4641))
- *(moq-mux)* keep the TS export hold across a rewind ([#4618](https://github.com/moq-dev/moq/pull/4618))

## [0.10.9](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.8...moq-mux-v0.10.9) - 2026-09-30

### Added

- *(srt)* select a program of a multi-program feed ([#4569](https://github.com/moq-dev/moq/pull/4569))
- *(moq-mux)* estimate the catalog framerate ([#4576](https://github.com/moq-dev/moq/pull/4576))
- *(cli)* linger export ts across a broadcast that leaves and returns ([#4504](https://github.com/moq-dev/moq/pull/4504))
- *(ts)* import one program of a multiplex, or each as its own broadcast ([#4505](https://github.com/moq-dev/moq/pull/4505))
- *(srt)* log the TS importer's per-stream counters on ingest ([#4506](https://github.com/moq-dev/moq/pull/4506))
- *(mux)* report every TS elementary stream's access units and quiet time ([#4502](https://github.com/moq-dev/moq/pull/4502))

### Fixed

- *(moq-mux)* signal a new time base when the DTS reserve steps the PCR back ([#4574](https://github.com/moq-dev/moq/pull/4574))
- *(mux)* publish the 48 kHz decoder rate for Opus imports ([#4443](https://github.com/moq-dev/moq/pull/4443))
- *(mux)* follow the stream's reorder depth in TS export ([#4500](https://github.com/moq-dev/moq/pull/4500))
- *(mux)* rebind single-track FLV export to a better rendition before the header ([#4445](https://github.com/moq-dev/moq/pull/4445))
- *(mux)* LOC video groups end with the duration marker ([#4450](https://github.com/moq-dev/moq/pull/4450))

## [0.10.8](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.7...moq-mux-v0.10.8) - 2026-09-27

### Added

- *(mux)* detect delay and jitter on JSON and binary tracks ([#4270](https://github.com/moq-dev/moq/pull/4270))

### Fixed

- *(fmp4)* carry Opus pre-skip and gain through dOps ([#4294](https://github.com/moq-dev/moq/pull/4294))
- *(egress)* single-rendition egress serves the best rendition ([#4293](https://github.com/moq-dev/moq/pull/4293))

## [0.10.7](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.6...moq-mux-v0.10.7) - 2026-09-26

### Added

- *(mux)* forward importer discontinuities through publishers ([#4239](https://github.com/moq-dev/moq/pull/4239))
- *(moq-mux)* catalog delay measures cross-rendition encoder lateness ([#4170](https://github.com/moq-dev/moq/pull/4170))

### Other

- rename CLAUDE.md to AGENTS.md ([#4235](https://github.com/moq-dev/moq/pull/4235))

## [0.10.6](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.5...moq-mux-v0.10.6) - 2026-09-26

### Other

- updated the following local packages: moq-net, moq-json, hang, moq-binary, moq-loc

## [0.10.5](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.4...moq-mux-v0.10.5) - 2026-09-25

### Added

- *(ffi)* advertise JSON tracks in the catalog, add binary data tracks ([#4137](https://github.com/moq-dev/moq/pull/4137))

### Fixed

- *(audio)* honor and validate Opus stream descriptions ([#4130](https://github.com/moq-dev/moq/pull/4130))

### Other

- *(capture)* drive native capture through clock edge cases in CI ([#4125](https://github.com/moq-dev/moq/pull/4125))

## [0.10.4](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.3...moq-mux-v0.10.4) - 2026-09-25

### Added

- *(libmoq)* advertise JSON tracks in the catalog, add binary data tracks ([#4073](https://github.com/moq-dev/moq/pull/4073))
- *(mux)* measure encoder flush jitter per rendition ([#3940](https://github.com/moq-dev/moq/pull/3940))

### Fixed

- *(moq-mux)* order TS export by media time, not arrival ([#4001](https://github.com/moq-dev/moq/pull/4001))

## [0.10.3](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.2...moq-mux-v0.10.3) - 2026-09-25

### Fixed

- *(moq-mux)* every TS elementary stream re-anchors below the live edge ([#3997](https://github.com/moq-dev/moq/pull/3997))
- *(net)* a broadcast exists only while announced ([#4021](https://github.com/moq-dev/moq/pull/4021))

## [0.10.2](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.1...moq-mux-v0.10.2) - 2026-09-24

### Other

- updated the following local packages: moq-net, moq-binary, moq-json, hang, moq-loc

## [0.10.1](https://github.com/moq-dev/moq/compare/moq-mux-v0.10.0...moq-mux-v0.10.1) - 2026-09-23

### Other

- updated the following local packages: moq-json, hang

## [0.10.0](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.16...moq-mux-v0.10.0) - 2026-09-23

### Added

- *(json)* edit a snapshot value through a closure ([#3889](https://github.com/moq-dev/moq/pull/3889))
- *(moq-mux)* record the TS mux rate and pad export to it ([#3831](https://github.com/moq-dev/moq/pull/3831))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(hang)* [**breaking**] unify catalog APIs ([#3813](https://github.com/moq-dev/moq/pull/3813))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(net)* [**breaking**] announce prefixes on every wire; consumers read paths ([#3770](https://github.com/moq-dev/moq/pull/3770))
- [**breaking**] borrow publisher finish so abort can still run ([#3714](https://github.com/moq-dev/moq/pull/3714))
- *(net)* [**breaking**] one name per announce, request, and origin config concept ([#3725](https://github.com/moq-dev/moq/pull/3725))
- *(json)* [**breaking**] Config means the same thing in json and binary ([#3718](https://github.com/moq-dev/moq/pull/3718))
- *(hang)* [**breaking**] one continuous broadcast clock at the catalog root ([#3675](https://github.com/moq-dev/moq/pull/3675))
- [**breaking**] refuse released spellings and drop unused deprecated APIs ([#3719](https://github.com/moq-dev/moq/pull/3719))
- *(drafts)* specify the MPEG-TS catalog extension and carry it over MSF ([#3720](https://github.com/moq-dev/moq/pull/3720))
- *(hang)* [**breaking**] timelines only move forward ([#3711](https://github.com/moq-dev/moq/pull/3711))

### Fixed

- *(moq-json)* a lost snapshot group is not fatal ([#3907](https://github.com/moq-dev/moq/pull/3907))
- *(moq-mux)* keep a group's last frame duration at its own scale ([#3906](https://github.com/moq-dev/moq/pull/3906))
- *(mux)* read the inline SI form every published moq-cli writes ([#3871](https://github.com/moq-dev/moq/pull/3871))
- *(ci)* repair nightly and meta-review failures ([#3799](https://github.com/moq-dev/moq/pull/3799))

### Other

- *(rs)* read constant-size chunks with as_chunks ([#3899](https://github.com/moq-dev/moq/pull/3899))
- *(quest)* complete the media release review ([#3878](https://github.com/moq-dev/moq/pull/3878))
- Unify mux track and rendition ownership ([#3857](https://github.com/moq-dev/moq/pull/3857))
- *(mux)* [**breaking**] share media rate policy ([#3840](https://github.com/moq-dev/moq/pull/3840))
- *(net)* [**breaking**] name path roles without new types ([#3826](https://github.com/moq-dev/moq/pull/3826))
- *(net)* [**breaking**] return the next deadline from driver polls ([#3828](https://github.com/moq-dev/moq/pull/3828))
- *(net)* [**breaking**] drive time and cache cleanup explicitly ([#3825](https://github.com/moq-dev/moq/pull/3825))
- *(mux)* stop copies_share_one_epoch racing the clock ([#3752](https://github.com/moq-dev/moq/pull/3752))
- Merge origin/main into dev
- Merge origin/main into dev

### Changed

- [**breaking**] One handle publishes a rendition. `catalog::Producer::{video,audio,text,track}` and
  their `Reserved` counterparts take the media track, container, and an optional config and return
  a `container::Producer<C, R>` that owns the catalog entry: `set` publishes or replaces the config,
  `modify` edits it through a guard (`Error::NotPublished` before the first `set`), `cut`/`finish`
  publish the measured estimate, and dropping the producer retires the entry. `catalog::Rendition`,
  `VideoTrack`, `AudioTrack`, `Reserved::producer`, `Producer::media_producer`, and `Producer::enroll`
  are private; `import::Track` and `import::TrackStream` drop their catalog-extension parameter.
  `RenditionConfig` requires `Clone + Send` and opts into estimate detection with `detects()`.
- [**breaking**] `catalog::Producer::lock` is now `modify` and returns a `Result`, refusing a
  finished catalog. A guard that fails to publish on drop aborts the catalog tracks with the error
  instead of logging a warning, so consumers and the next `modify` both see it. `Guard::commit` is
  unchanged and leaves the tracks open on failure.
- [**breaking**] Advertise the broadcast timeline through `catalog.archive`
  (`hang::catalog::Archive`). `timeline::Producer::section` returns `Archive`.
- [**breaking**] Replace `timeline::Config::wall` with the broadcast `Clock`'s fixed wall
  mapping, advertised at the catalog root as `clock: { wall, timescale }` independently of
  any archive. `catalog::Config::with_clock` names the content's real start for an import;
  `catalog::Producer::clock` shares the epoch. Zero timescales, walls before the moq epoch,
  and walls past the JSON-safe integer range are refused.
- `import::ContainerStream::new` takes a bare `ContainerFormat` instead of a `ContainerInit`. It
  only ever read the format, so the init's leading bytes were accepted and dropped. A stream
  recovers its own framing, so push everything through `decode` instead.

- Import formats are typed: `import::{AudioFormat, VideoFormat, ContainerFormat}` replace the format
  string on each `Init`, so a format of the wrong kind no longer compiles. `FromStr` accepts every
  alias and is where a caller crossing a string boundary finds out, reporting `Error::WrongKind`
  with the kind that does take it. `Display` gives the canonical name, so aliases like `h264` and
  `avc3` no longer produce differently named tracks.
- `Error::NotSelfDescribing` replaces the unknown-format error `TrackStream::video` raised for a
  video codec a raw byte stream cannot be split into.
- `import::Track::new` splits into `Track::audio` and `Track::video`, `import::TrackStream::new`
  becomes `TrackStream::video`, and `import::Init` splits into `AudioInit`, `VideoInit`, and
  `ContainerInit`. Each entry point takes only the fields its kind can honor, so a video hint on an
  audio import or a label on a container is no longer expressible.
- `Error::UnsupportedField` becomes `Error::WrongKind`, which names the kind that does handle the
  format rather than reporting it as unknown. `import::Kind::of` exposes the same classification.

### Added

- `rate::{Policy, Control}`, the media bitrate policy audio, video, and transcode senders share
  (moved from `moq_video::encode::rate`). An inverted policy starts at its ceiling.
- Propagate rendition labels through single-track media imports.
- `Clock::with_wall` / `Clock::new_at` for imports and synthetic sources, `Clock::source`
  translating a source's own zero onto the broadcast mapping (first frame anchors live, a
  reset re-anchors forward preserving the idle gap, in-group B-frame reordering survives),
  and `Error::UnmappableTimestamp` refusing a mapping that would move backwards past the
  broadcast's start or out of range.
- `From<hang::catalog::VideoConfig> for catalog::VideoHint`, a total conversion for a caller that
  already has a whole rendition. Replaces the per-field copy in `moq-video`, which dropped the label.

### Changed

- `import::Container::new` and `import::ContainerStream::new` take an `import::Init` instead of a
  format and buffer, and reject the single-rendition `label` and `video` fields rather than
  dropping them.
- An audio format rejects an `import::Init` video hint instead of dropping it.
- `catalog::VideoHint::label` is no longer public. `import::Init::label` is the single source of a
  rendition label, matching the hang draft, which classifies it as a common rendition field.

## [0.9.16](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.15...moq-mux-v0.9.16) - 2026-09-17

### Fixed

- bump h264-parser to 0.4.2 ([#3707](https://github.com/moq-dev/moq/pull/3707))

## [0.9.15](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.14...moq-mux-v0.9.15) - 2026-09-13

### Other

- updated the following local packages: kio, moq-net, hang, moq-json, moq-loc

## [0.9.14](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.13...moq-mux-v0.9.14) - 2026-09-09

### Added

- *(obs)* add connection stats and encoding controls to the MoQ dock ([#3453](https://github.com/moq-dev/moq/pull/3453))
- *(moq-mux)* count and log MPEG-TS audio resyncs ([#3372](https://github.com/moq-dev/moq/pull/3372))

### Fixed

- *(moq-net)* a group consumer is one cursor, so an evicted group skips instead of ending the export ([#3515](https://github.com/moq-dev/moq/pull/3515))
- *(mux)* refuse an fMP4 fragment whose decode time doesn't advance ([#3495](https://github.com/moq-dev/moq/pull/3495))
- *(moq-mux)* recover buffered TS output after a rewind ([#3375](https://github.com/moq-dev/moq/pull/3375))
- *(moq-mux)* slice the TS export on the PCR grid ([#3351](https://github.com/moq-dev/moq/pull/3351))
- *(moq-mux)* keep H.265 suffix SEI on the access unit it follows ([#3384](https://github.com/moq-dev/moq/pull/3384))
- *(moq-mux)* drive the fMP4 export poll with a loop, not tail recursion ([#3333](https://github.com/moq-dev/moq/pull/3333))

### Other

- make the agent guides minimal and situational ([#3469](https://github.com/moq-dev/moq/pull/3469))
- *(deps)* bump the cargo group across 1 directory with 5 updates ([#3395](https://github.com/moq-dev/moq/pull/3395))

## [0.9.13](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.12...moq-mux-v0.9.13) - 2026-09-02

### Other

- updated the following local packages: moq-net, hang, moq-json, moq-loc

## [0.9.12](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.11...moq-mux-v0.9.12) - 2026-09-01

### Other

- *(rs)* simplify poll propagation ([#3307](https://github.com/moq-dev/moq/pull/3307))

## [0.9.11](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.10...moq-mux-v0.9.11) - 2026-09-01

### Fixed

- *(moq-mux)* wait for late groups within the latency budget ([#3271](https://github.com/moq-dev/moq/pull/3271))

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.9.10](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.9...moq-mux-v0.9.10) - 2026-08-26

### Added

- *(moq-gst)* select media container for sink pads ([#2997](https://github.com/moq-dev/moq/pull/2997))

### Fixed

- *(net)* restore dynamic routing APIs ([#3038](https://github.com/moq-dev/moq/pull/3038))
- *(net)* deprecate unsupported dynamic routing ([#3029](https://github.com/moq-dev/moq/pull/3029))

## [0.9.9](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.8...moq-mux-v0.9.9) - 2026-08-24

### Fixed

- *(audio)* drain Opus lookahead on finish ([#3008](https://github.com/moq-dev/moq/pull/3008))
- *(moq-cli)* pace the TS stdout export on each frame's timestamp ([#3006](https://github.com/moq-dev/moq/pull/3006))
- *(moq-mux)* map containers onto MSF packaging one to one ([#2987](https://github.com/moq-dev/moq/pull/2987))
- *(moq-mux)* emit the TS PCR as a uniform grid, not the per-unit decode clock ([#2967](https://github.com/moq-dev/moq/pull/2967))

## [0.9.8](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.7...moq-mux-v0.9.8) - 2026-08-20

### Added

- *(hang)* signal stalled video renditions ([#2865](https://github.com/moq-dev/moq/pull/2865))

### Fixed

- *(moq-mux)* compile on wasm32, and gate it so it stays that way
- *(moq-mux)* accept refreshed clocks on TS duplicates ([#2891](https://github.com/moq-dev/moq/pull/2891))

## [0.9.7](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.6...moq-mux-v0.9.7) - 2026-08-14

### Added

- *(bindings)* fetch and decode a retained media group ([#2827](https://github.com/moq-dev/moq/pull/2827))

### Fixed

- *(mux)* derive missing video geometry ([#2840](https://github.com/moq-dev/moq/pull/2840))
- *(path)* resolve catalog references like URLs ([#2855](https://github.com/moq-dev/moq/pull/2855))
- *(moq-mux)* stop publishing audio spliced across a TS discontinuity ([#2823](https://github.com/moq-dev/moq/pull/2823))
- *(moq-mux)* anchor the TS table cadence to the media timeline ([#2825](https://github.com/moq-dev/moq/pull/2825))

## [0.9.6](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.5...moq-mux-v0.9.6) - 2026-08-13

### Added

- *(moq-video)* advertise the catalog rendition before the first keyframe ([#2768](https://github.com/moq-dev/moq/pull/2768))

### Fixed

- *(moq-mux)* resync TS audio instead of aborting the broadcast ([#2751](https://github.com/moq-dev/moq/pull/2751))

### Other

- *(deps)* bump cargo group and support mp4-atom 0.15 ([#2728](https://github.com/moq-dev/moq/pull/2728))

## [0.9.5](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.4...moq-mux-v0.9.5) - 2026-08-07

### Added

- *(moq-mux)* add stateful per-frame fMP4 fragmenting
- *(moq-mux)* timescale control, and two duration fixes ([#2693](https://github.com/moq-dev/moq/pull/2693))

## [0.9.4](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.3...moq-mux-v0.9.4) - 2026-08-06

### Added

- *(hang)* declare a configurable 30s retention on media tracks, and fix relayed cache misses ([#2615](https://github.com/moq-dev/moq/pull/2615))

### Fixed

- *(moq-mux)* make the synthesized fMP4 init playable on strict players ([#2679](https://github.com/moq-dev/moq/pull/2679))

## [0.9.3](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.2...moq-mux-v0.9.3) - 2026-08-05

### Fixed

- *(hang)* reverse bits, not bytes, in the HEVC codec string ([#2658](https://github.com/moq-dev/moq/pull/2658))

### Other

- *(rs)* clean up pedantic clippy warnings ([#2621](https://github.com/moq-dev/moq/pull/2621))

## [0.9.2](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.1...moq-mux-v0.9.2) - 2026-08-03

### Fixed

- *(loc)* adopt the draft-ietf-moq-loc-04 Timestamp code point, and align relay-hops with lite-06 ([#2581](https://github.com/moq-dev/moq/pull/2581))

### Other

- *(deps)* bump the cargo group with 2 updates ([#2591](https://github.com/moq-dev/moq/pull/2591))

## [0.9.1](https://github.com/moq-dev/moq/compare/moq-mux-v0.9.0...moq-mux-v0.9.1) - 2026-07-27

### Added

- *(mux)* expose catalog bitrate/jitter measurement as catalog::Estimator ([#2530](https://github.com/moq-dev/moq/pull/2530))

## [0.9.0](https://github.com/moq-dev/moq/compare/moq-mux-v0.8.2...moq-mux-v0.9.0) - 2026-07-25

### Added

- *(moq-mux)* caller-driven audio grouping via dumb importers ([#2496](https://github.com/moq-dev/moq/pull/2496))

### Fixed

- *(opus)* propagate pre-skip and encoder controls ([#2492](https://github.com/moq-dev/moq/pull/2492))

## [0.8.2](https://github.com/moq-dev/moq/compare/moq-mux-v0.8.1...moq-mux-v0.8.2) - 2026-07-24

### Added

- *(moq-mux,moq-boy)* mark discontinuities, and never time a sample across one ([#2475](https://github.com/moq-dev/moq/pull/2475))

## [0.8.1](https://github.com/moq-dev/moq/compare/moq-mux-v0.8.0...moq-mux-v0.8.1) - 2026-07-23

### Added

- *(mux)* hvc1 support for import::Track ([#2444](https://github.com/moq-dev/moq/pull/2444))

### Other

- *(rust)* pin the toolchain and correct the MSRV claims ([#2462](https://github.com/moq-dev/moq/pull/2462))

## [0.8.0](https://github.com/moq-dev/moq/compare/moq-mux-v0.7.6...moq-mux-v0.8.0) - 2026-07-22

### Added

- *(mux)* preserve the TS service layer as opaque SI sections ([#2440](https://github.com/moq-dev/moq/pull/2440))

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))
- *(mux)* emit timelines from the fMP4 CMAF passthrough importer ([#2428](https://github.com/moq-dev/moq/pull/2428))
- *(moq-mux)* emit per-frame fragments without waiting for a successor frame ([#2426](https://github.com/moq-dev/moq/pull/2426))

### Other

- *(mux)* cover the per-PID SI repetition interval ([#2447](https://github.com/moq-dev/moq/pull/2447))
- *(mux)* extract shared video-import catalog helper ([#2425](https://github.com/moq-dev/moq/pull/2425))
- [**breaking**] pre-bump API polish across the release batch ([#2423](https://github.com/moq-dev/moq/pull/2423))
- *(mux)* [**breaking**] unseal catalog renditions and make timelines explicit/shareable ([#2420](https://github.com/moq-dev/moq/pull/2420))
- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
- Merge branch 'main' into dev

## [0.7.6](https://github.com/moq-dev/moq/compare/moq-mux-v0.7.5...moq-mux-v0.7.6) - 2026-07-18

### Fixed

- *(moq-mux)* strip edit lists from the CMAF init ([#2383](https://github.com/moq-dev/moq/pull/2383))

### Other

- *(moq-mux)* bump mp4-atom to 0.14 ([#2391](https://github.com/moq-dev/moq/pull/2391))

## [0.7.5](https://github.com/moq-dev/moq/compare/moq-mux-v0.7.4...moq-mux-v0.7.5) - 2026-07-16

### Added

- *(moq-mux)* cut(end) as the group boundary ([#2270](https://github.com/moq-dev/moq/pull/2270))

### Fixed

- *(moq-hls)* honor byte ranges and map changes ([#2271](https://github.com/moq-dev/moq/pull/2271))

## [0.7.4](https://github.com/moq-dev/moq/compare/moq-mux-v0.7.3...moq-mux-v0.7.4) - 2026-07-12

### Other

- split into snapshot/stream modules and expose JSON tracks through moq-ffi/libmoq ([#2196](https://github.com/moq-dev/moq/pull/2196))

## [0.7.3](https://github.com/moq-dev/moq/compare/moq-mux-v0.7.2...moq-mux-v0.7.3) - 2026-07-09

### Fixed

- *(moq-mux)* match per-rendition init track id to its fragments ([#2104](https://github.com/moq-dev/moq/pull/2104))

### Other

- Per-track timeline index for each media track ([#2109](https://github.com/moq-dev/moq/pull/2109))

## [0.7.2](https://github.com/moq-dev/moq/compare/moq-mux-v0.7.1...moq-mux-v0.7.2) - 2026-07-05

### Other

- *(deps)* bump the cargo group with 9 updates ([#2098](https://github.com/moq-dev/moq/pull/2098))
- [codex] fix AAC catalog description ([#2093](https://github.com/moq-dev/moq/pull/2093))

## [0.7.1](https://github.com/moq-dev/moq/compare/moq-mux-v0.7.0...moq-mux-v0.7.1) - 2026-07-04

### Added

- *(moq-rtmp,moq-mux)* enhanced-RTMP capsEx negotiation + multitrack ([#2068](https://github.com/moq-dev/moq/pull/2068))
- *(moq-mux)* add FLAC support (catalog + mp4/mkv import/export) ([#1969](https://github.com/moq-dev/moq/pull/1969))
- *(moq-mux,moq-gst)* MP3 support for MKV and GStreamer ([#1970](https://github.com/moq-dev/moq/pull/1970))
- *(moq-mux)* add MP3 audio support for FLV/RTMP ([#1967](https://github.com/moq-dev/moq/pull/1967))
- *(moq-mux)* Opus audio over MPEG-TS (import + export) ([#1965](https://github.com/moq-dev/moq/pull/1965))

### Fixed

- *(moq-mux)* treat H.264 recovery-point SEI as an open-GOP keyframe ([#2066](https://github.com/moq-dev/moq/pull/2066))

### Other

- [codex] fix FLV export DTS timestamps
- [codex] fix timestamp elapsed arithmetic ([#2051](https://github.com/moq-dev/moq/pull/2051))
- [codex] Future-proof moq-net metadata structs ([#2046](https://github.com/moq-dev/moq/pull/2046))
- [codex] fix fMP4 composition offsets ([#2015](https://github.com/moq-dev/moq/pull/2015))
- Add track name to the consumer skip/reset logs ([#2012](https://github.com/moq-dev/moq/pull/2012))

## [0.7.0](https://github.com/moq-dev/moq/compare/moq-mux-v0.6.0...moq-mux-v0.7.0) - 2026-06-30

### Added

- *(moq-rtc)* add WebRTC (WHIP/WHEP) gateway ([#1916](https://github.com/moq-dev/moq/pull/1916))
- *(moq-srt)* bidirectional SRT/MPEG-TS gateway (+ timestamped ts::Export) ([#1915](https://github.com/moq-dev/moq/pull/1915))
- *(moq-rtmp)* RTMP/E-RTMP gateway + enhanced-RTMP FLV codecs on main ([#1914](https://github.com/moq-dev/moq/pull/1914))
- *(hang)* compressed catalog track (catalog.json.z) ([#1904](https://github.com/moq-dev/moq/pull/1904))
- *(json)* group-scoped DEFLATE compression with browser support ([#1897](https://github.com/moq-dev/moq/pull/1897))
- *(moq-mux)* clear consumer buffer when group timestamps rewind ([#1884](https://github.com/moq-dev/moq/pull/1884))

### Fixed

- *(moq-mux)* codec/container correctness fixes from #1918 review ([#1923](https://github.com/moq-dev/moq/pull/1923)) ([#1925](https://github.com/moq-dev/moq/pull/1925))

### Other

- drop redundant non_exhaustive on select builders ([#1944](https://github.com/moq-dev/moq/pull/1944))
- unify rendition selection behind select::Broadcast
- API cleanup before the semver bump ([#1941](https://github.com/moq-dev/moq/pull/1941))
- [codex] Route HLS CLI import through moq-hls ([#1939](https://github.com/moq-dev/moq/pull/1939))
- Fix fMP4 zero-duration samples ([#1933](https://github.com/moq-dev/moq/pull/1933))
- [codex] Backport moq-hls to main ([#1924](https://github.com/moq-dev/moq/pull/1924))
- Backport moq-mux to main (adapted to main's moq-net, no wire/API breaks) ([#1918](https://github.com/moq-dev/moq/pull/1918))

### Changed

- Emit MSF catalogs at draft-ietf-moq-msf-01: `version` is the string `"draft-01"` and init data is carried via the root `initDataList` + per-track `initRef`. The MSF consumer still accepts draft-00 (numeric `version`, inline `initData`).

## [0.6.0](https://github.com/moq-dev/moq/compare/moq-mux-v0.5.6...moq-mux-v0.6.0) - 2026-06-23

### Added

- *(catalog)* expose untyped catalog extensions via moq-ffi and libmoq ([#1886](https://github.com/moq-dev/moq/pull/1886))
- *(moq-mux)* generic verbatim MPEG-TS carriage (mpegts catalog section) ([#1815](https://github.com/moq-dev/moq/pull/1815))

### Fixed

- *(moq-mux)* author DTS for B-frame MPEG-TS export ([#1843](https://github.com/moq-dev/moq/pull/1843))
- *(moq-mux)* carry all distinct SPS/PPS/VPS through transmux, not just the last seen ([#1812](https://github.com/moq-dev/moq/pull/1812))

### Other

- move moq-cli's TS verbatim coverage into moq-mux ([#1879](https://github.com/moq-dev/moq/pull/1879))

## [0.5.6](https://github.com/moq-dev/moq/compare/moq-mux-v0.5.5...moq-mux-v0.5.6) - 2026-06-17

### Added

- *(json)* default delta_ratio to 8, count only delta bytes ([#1765](https://github.com/moq-dev/moq/pull/1765))

## [0.5.5](https://github.com/moq-dev/moq/compare/moq-mux-v0.5.4...moq-mux-v0.5.5) - 2026-06-16

### Fixed

- *(moq-mux)* confirm TS sync lock before trusting a candidate sync byte ([#1697](https://github.com/moq-dev/moq/pull/1697))

### Other

- Add FLV (Flash Video / RTMP) container support to moq-mux ([#1745](https://github.com/moq-dev/moq/pull/1745))
- Mux import with existing track ([#1684](https://github.com/moq-dev/moq/pull/1684))
- ingest and export legacy non-browser broadcast audio over MPEG-TS mp2, ac-3 & e-ac-3 ([#1701](https://github.com/moq-dev/moq/pull/1701))
- harden the scte35_inject fixture generator ([#1696](https://github.com/moq-dev/moq/pull/1696))
- *(moq-mux)* SIMD-accelerate MPEG-TS sync byte resync ([#1695](https://github.com/moq-dev/moq/pull/1695))
- SIMD start-code scanning via memchr ([#1694](https://github.com/moq-dev/moq/pull/1694))
- export SCTE-35 sections back to MPEG-TS ([#1685](https://github.com/moq-dev/moq/pull/1685))
- ingest SCTE-35 from MPEG-TS, and tolerate mid-stream joins ([#1617](https://github.com/moq-dev/moq/pull/1617))

## [0.5.4](https://github.com/moq-dev/moq/compare/moq-mux-v0.5.3...moq-mux-v0.5.4) - 2026-06-10

### Added

- *(moq-video,moq-cli)* webcam capture and publish ([#1669](https://github.com/moq-dev/moq/pull/1669))
- *(hang,json,moq-mux)* generic catalog with application extensions ([#1658](https://github.com/moq-dev/moq/pull/1658))
- *(moq-json)* JSON Merge Patch snapshot/delta helper, route hang catalog through it ([#1655](https://github.com/moq-dev/moq/pull/1655))
- *(moq-mux)* add VP8 and VP9 codec modules (import + fMP4 export) ([#1625](https://github.com/moq-dev/moq/pull/1625))

### Fixed

- *(moq-mux)* keep catalog Consumer Clone + stable FramedFormat discriminants ([#1661](https://github.com/moq-dev/moq/pull/1661))

## [0.5.3](https://github.com/moq-dev/moq/compare/moq-mux-v0.5.2...moq-mux-v0.5.3) - 2026-06-03

### Other

- add MPEG-TS (transport stream) import and export ([#1587](https://github.com/moq-dev/moq/pull/1587))
- synthesize AAC esds in fMP4 export; guard MKV header race ([#1593](https://github.com/moq-dev/moq/pull/1593))

## [0.5.2](https://github.com/moq-dev/moq/compare/moq-mux-v0.5.1...moq-mux-v0.5.2) - 2026-05-30

### Other

- rename conducer crate to kio ([#1547](https://github.com/moq-dev/moq/pull/1547))
- add seek(sequence) on importers for explicit group boundaries ([#1515](https://github.com/moq-dev/moq/pull/1515))

## [0.5.1](https://github.com/moq-dev/moq/compare/moq-mux-v0.5.0...moq-mux-v0.5.1) - 2026-05-24

### Other

- *(rs)* add cargo-deny and resolve outstanding advisories ([#1486](https://github.com/moq-dev/moq/pull/1486))
- non_exhaustive VideoConfig/AudioConfig with constructors ([#1485](https://github.com/moq-dev/moq/pull/1485))

## [0.5.0](https://github.com/moq-dev/moq/compare/moq-mux-v0.4.2...moq-mux-v0.5.0) - 2026-05-23

### Added

- Unified CMSF/Hang pipeline (cleanup of #1429) ([#1444](https://github.com/moq-dev/moq/pull/1444))

### Other

- Tag audio sources with a kind to drive Opus encoder settings ([#1446](https://github.com/moq-dev/moq/pull/1446))
- Add Low Overhead Container (LOC) frame format support ([#1388](https://github.com/moq-dev/moq/pull/1388))
- Add Matroska/WebM import and export support ([#1438](https://github.com/moq-dev/moq/pull/1438))
- Auto-detect catalog format from broadcast name extension ([#1394](https://github.com/moq-dev/moq/pull/1394))
- re-emit deprecated CMAF timescale/trackId in catalog ([#1440](https://github.com/moq-dev/moq/pull/1440))

## [0.4.2](https://github.com/moq-dev/moq/compare/moq-mux-v0.4.1...moq-mux-v0.4.2) - 2026-05-20

### Other

- rename moq-lite package to moq-net ([#1428](https://github.com/moq-dev/moq/pull/1428))

## [0.4.1](https://github.com/moq-dev/moq/compare/moq-mux-v0.4.0...moq-mux-v0.4.1) - 2026-05-18

### Other

- send each frame as its own group ([#1414](https://github.com/moq-dev/moq/pull/1414))
- Expose track name and used/unused activity signals ([#1398](https://github.com/moq-dev/moq/pull/1398))
- Fix reading catalogs ([#1404](https://github.com/moq-dev/moq/pull/1404))

## [0.4.0](https://github.com/moq-dev/moq/compare/moq-mux-v0.3.9...moq-mux-v0.4.0) - 2026-05-07

### Other

- moq-mux backport + dual-API cleanup ([#1341](https://github.com/moq-dev/moq/pull/1341))
- tighten public API surface and remove deprecated methods ([#1378](https://github.com/moq-dev/moq/pull/1378))
- Revert moq-lite FETCH/Subscription API changes ([#1372](https://github.com/moq-dev/moq/pull/1372))
- backport Subscription model API for FETCH readiness ([#1348](https://github.com/moq-dev/moq/pull/1348))
- hop-based clustering ([#1322](https://github.com/moq-dev/moq/pull/1322))

## [0.3.9](https://github.com/moq-dev/moq/compare/moq-mux-v0.3.8...moq-mux-v0.3.9) - 2026-04-19

### Other

- Add README files for Rust crates ([#1284](https://github.com/moq-dev/moq/pull/1284))
- Clarify group delivery semantics with recv_group and next_group_ordered ([#1324](https://github.com/moq-dev/moq/pull/1324))

## [0.3.8](https://github.com/moq-dev/moq/compare/moq-mux-v0.3.7...moq-mux-v0.3.8) - 2026-04-09

### Other

- Add import statistics tracking and reporting ([#1242](https://github.com/moq-dev/moq/pull/1242))
- Add bandwidth estimation for adaptive bitrate control ([#1208](https://github.com/moq-dev/moq/pull/1208))

## [0.3.7](https://github.com/moq-dev/moq/compare/moq-mux-v0.3.6...moq-mux-v0.3.7) - 2026-04-07

### Other

- Add jitter tracking to video codecs and catalog metadata ([#1220](https://github.com/moq-dev/moq/pull/1220))

## [0.3.6](https://github.com/moq-dev/moq/compare/moq-mux-v0.3.5...moq-mux-v0.3.6) - 2026-04-03

### Other

- Auto-pause emulation when no viewers are watching ([#1201](https://github.com/moq-dev/moq/pull/1201))
- release ([#1174](https://github.com/moq-dev/moq/pull/1174))

## [0.3.5](https://github.com/moq-dev/moq/compare/moq-mux-v0.3.4...moq-mux-v0.3.5) - 2026-04-03

### Added

- *(moq-relay)* on-demand key resolution via --auth-keys ([#1188](https://github.com/moq-dev/moq/pull/1188))

### Other

- Bump moq-mux version from 0.3.4 to 0.3.5 ([#1198](https://github.com/moq-dev/moq/pull/1198))
- Add moq-relay release workflow and Nix cache configuration ([#1178](https://github.com/moq-dev/moq/pull/1178))
- Update dependencies including breaking changes ([#1175](https://github.com/moq-dev/moq/pull/1175))

## [0.3.4](https://github.com/moq-dev/moq/compare/moq-mux-v0.3.3...moq-mux-v0.3.4) - 2026-03-26

### Other

- Use typed ordered::Consumer for video/audio in moq-ffi ([#1163](https://github.com/moq-dev/moq/pull/1163))

## [0.3.3](https://github.com/moq-dev/moq/compare/moq-mux-v0.3.2...moq-mux-v0.3.3) - 2026-03-25

### Other

- Add Avc1 import for AVCC-formatted H.264 ([#1161](https://github.com/moq-dev/moq/pull/1161))
- Add generic ordered::Consumer/Producer to moq-mux ([#1155](https://github.com/moq-dev/moq/pull/1155))

## [0.3.2](https://github.com/moq-dev/moq/compare/moq-mux-v0.3.1...moq-mux-v0.3.2) - 2026-03-13

### Other

- Uniffi async objects ([#1071](https://github.com/moq-dev/moq/pull/1071))
- Set MSRV to 1.85 (edition 2024) ([#1083](https://github.com/moq-dev/moq/pull/1083))

## [0.3.0](https://github.com/moq-dev/moq/compare/moq-mux-v0.2.1...moq-mux-v0.3.0) - 2026-03-03

### Fixed

- mask AAC profile to 5 bits to prevent shift overflow ([#1028](https://github.com/moq-dev/moq/pull/1028))
- `Fmp4::init_audio()` doesn't populate description for AAC, causing downstream format mismatch ([#1024](https://github.com/moq-dev/moq/pull/1024))

### Other

- OrderedProducer API with max_group_duration ([#1007](https://github.com/moq-dev/moq/pull/1007))
- Tweak the API to revert some breaking changes. ([#1036](https://github.com/moq-dev/moq/pull/1036))
- Add typed initialization for Opus and AAC in moq-mux ([#1034](https://github.com/moq-dev/moq/pull/1034))
- Cache and re-insert parameter sets before keyframes in H.264/H.265 ([#1030](https://github.com/moq-dev/moq/pull/1030))
- Add moq-msf crate for MSF catalog support ([#993](https://github.com/moq-dev/moq/pull/993))
- Replace tokio::sync::watch with custom Producer/Subscriber ([#996](https://github.com/moq-dev/moq/pull/996))

## [0.2.1](https://github.com/moq-dev/moq/compare/moq-mux-v0.2.0...moq-mux-v0.2.1) - 2026-02-12

### Other

- (AI) Add support for quiche to moq-native ([#928](https://github.com/moq-dev/moq/pull/928))

## [0.2.0](https://github.com/moq-dev/moq/compare/moq-mux-v0.1.0...moq-mux-v0.2.0) - 2026-02-09

### Other

- AV1 decoder ([#920](https://github.com/moq-dev/moq/pull/920))
- Split Decoder into Decoder and StreamDecoder variants. ([#912](https://github.com/moq-dev/moq/pull/912))
- Use `moq` instead of `hang` for some crates ([#906](https://github.com/moq-dev/moq/pull/906))
