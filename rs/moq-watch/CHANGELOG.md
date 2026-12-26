# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.1](https://github.com/moq-dev/moq/compare/moq-watch-v0.0.0...moq-watch-v0.0.1) - 2026-12-26

### Added

- *(cli)* structured play metrics, mono audio files, and audio kind for raw imports ([#13975](https://github.com/moq-dev/moq/pull/13975))
- *(video)* warn once when kodecs-h264 encodes slower than real time ([#13088](https://github.com/moq-dev/moq/pull/13088))
- *(publish)* adapt bitrate from viewer echo reports ([#12741](https://github.com/moq-dev/moq/pull/12741))
- *(watch)* buffer early native playback with bounded lookahead ([#12740](https://github.com/moq-dev/moq/pull/12740))
- *(moq-watch)* native player crate behind moq play, with bandwidth ABR ([#12632](https://github.com/moq-dev/moq/pull/12632))

### Fixed

- bound cap marks, buffered video memory, and remembered WebSocket wins ([#14130](https://github.com/moq-dev/moq/pull/14130))
- *(audio)* start automatic playout at 40 ms and honor short fixed delays for pulled PCM ([#13912](https://github.com/moq-dev/moq/pull/13912))
- *(mux,watch)* start live joins on a whole group that has time to arrive ([#13477](https://github.com/moq-dev/moq/pull/13477))
- *(play)* capture adaptive playback into one Y4M file ([#13525](https://github.com/moq-dev/moq/pull/13525))
- *(watch)* play a burst from its opening when joining with lookahead ([#13400](https://github.com/moq-dev/moq/pull/13400))
- *(watch,hang)* 0.22 audit reverts, moq-watch _test gate, and Thumbnail Track.Range alignment ([#13273](https://github.com/moq-dev/moq/pull/13273))
- *(watch)* ease native video onto higher playout delays ([#12998](https://github.com/moq-dev/moq/pull/12998))
- *(play)* fail moq play to files when a track is cut short ([#13002](https://github.com/moq-dev/moq/pull/13002))

### Other

- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(rs)* consolidate the json, auth, watch, crypto, qmux and media library suites ([#13946](https://github.com/moq-dev/moq/pull/13946))
- Bounded automatic playback delay in Rust and CLI ([#14000](https://github.com/moq-dev/moq/pull/14000))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- *(watch)* play the wide-delay tune-in burst on mocked time ([#13493](https://github.com/moq-dev/moq/pull/13493))
- streamline documentation and add auth, hosting, media, robotics, and framework guides ([#12752](https://github.com/moq-dev/moq/pull/12752))
- Prevent video replay after WebTransport reconnect or relay GOAWAY ([#12799](https://github.com/moq-dev/moq/pull/12799))
- Static Hang catalogs and eager hinted sync.interval in moq-mux and @moq/publish ([#12313](https://github.com/moq-dev/moq/pull/12313))
- Add device-independent headless Y4M/WAV I/O and listener bandwidth adaptation to moq CLI ([#12736](https://github.com/moq-dev/moq/pull/12736))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- trim unused media and routing code and enforce Fallow checks ([#12768](https://github.com/moq-dev/moq/pull/12768))
