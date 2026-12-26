# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.12](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.11...moq-cli-v0.22.12) - 2026-12-26

### Added

- *(webrtc)* serve WHIP and WHEP as ICE-lite with bounded pending sessions ([#14215](https://github.com/moq-dev/moq/pull/14215))
- *(mux,hang,cli)* replay catalog history in unbounded fMP4, MP4, H.264, and H.265 exports ([#14019](https://github.com/moq-dev/moq/pull/14019))
- *(cli)* read MKV and FLV exports from the start unless --delay is set ([#13972](https://github.com/moq-dev/moq/pull/13972))
- *(kixel-net,moq-auth)* add push and listen prefix grants ([#14067](https://github.com/moq-dev/moq/pull/14067))
- *(cli)* structured play metrics, mono audio files, and audio kind for raw imports ([#13975](https://github.com/moq-dev/moq/pull/13975))
- *(hang,srt)* carry SRT ingest link stats in broadcast reports ([#13958](https://github.com/moq-dev/moq/pull/13958))
- *(cli)* moq play --lookahead for faster-than-real-time media ([#13826](https://github.com/moq-dev/moq/pull/13826))
- *(audio)* per-app audio capture on macOS ([#13381](https://github.com/moq-dev/moq/pull/13381))
- *(mux)* size the default export delay from the source and fail empty tracks ([#13364](https://github.com/moq-dev/moq/pull/13364))
- *(hls,webrtc,cli)* resolve cross-broadcast catalog references in HLS and WHEP export ([#13298](https://github.com/moq-dev/moq/pull/13298))
- *(relay)* serve every HTTP listener with progress deadlines ([#13339](https://github.com/moq-dev/moq/pull/13339))
- *(cli)* name the right import format for a mismatched stdin container ([#13328](https://github.com/moq-dev/moq/pull/13328))
- *(video,cli)* retain unwatched simulcast rungs while funded ([#13333](https://github.com/moq-dev/moq/pull/13333))
- *(auth)* let an auth server attach metadata to a connection ([#13270](https://github.com/moq-dev/moq/pull/13270))
- *(net,mux)* bound the live tracks one ingested publisher holds ([#12886](https://github.com/moq-dev/moq/pull/12886))
- *(video)* warn once when kodecs-h264 encodes slower than real time ([#13088](https://github.com/moq-dev/moq/pull/13088))
- *(cli)* group help, explain startup failures and reuse relay certificate pairs ([#13105](https://github.com/moq-dev/moq/pull/13105))
- *(audio)* encode AAC-LC and decode HE-AAC in software ([#13004](https://github.com/moq-dev/moq/pull/13004))
- *(video)* encode AV1 through VA-API ([#12846](https://github.com/moq-dev/moq/pull/12846))
- *(archive)* list a growing archive only while it is read ([#12899](https://github.com/moq-dev/moq/pull/12899))
- *(moq-srt)* enforce a listener's minimum AES key length ([#12848](https://github.com/moq-dev/moq/pull/12848))
- *(publish)* adapt bitrate from viewer echo reports ([#12741](https://github.com/moq-dev/moq/pull/12741))
- *(webrtc)* finish WHIP and WHEP imports before detach ([#12756](https://github.com/moq-dev/moq/pull/12756))
- *(publish)* serve JPEG thumbnails on demand from browser capture and moq CLI ([#12707](https://github.com/moq-dev/moq/pull/12707))
- *(srt)* add caller-selectable AES-128/192/256 key length ([#12699](https://github.com/moq-dev/moq/pull/12699))
- *(moq-watch)* native player crate behind moq play, with bandwidth ABR ([#12632](https://github.com/moq-dev/moq/pull/12632))

### Fixed

- *(relay)* bound unfinished TCP handshakes and /announced reads per source ([#14190](https://github.com/moq-dev/moq/pull/14190))
- *(video)* compile only the platform's own wgpu backend ([#14066](https://github.com/moq-dev/moq/pull/14066))
- *(moq-cli)* name the current command in older commands' help ([#14070](https://github.com/moq-dev/moq/pull/14070))
- *(cli)* log the bound certificate endpoint address ([#13823](https://github.com/moq-dev/moq/pull/13823))
- *(hls)* serve Low-Latency HLS only when opted in ([#13757](https://github.com/moq-dev/moq/pull/13757))
- *(cli)* code a mono microphone as mono Opus in import capture ([#13731](https://github.com/moq-dev/moq/pull/13731))
- *(cli)* code a mono WAV as mono Opus in import raw ([#13720](https://github.com/moq-dev/moq/pull/13720))
- *(cli)* open the catalog once at export startup ([#13654](https://github.com/moq-dev/moq/pull/13654))
- *(cli)* export reads from the start unless --max-delay is set ([#13631](https://github.com/moq-dev/moq/pull/13631))
- *(mux,watch)* start live joins on a whole group that has time to arrive ([#13477](https://github.com/moq-dev/moq/pull/13477))
- *(play)* capture adaptive playback into one Y4M file ([#13525](https://github.com/moq-dev/moq/pull/13525))
- *(net)* answer NOT_FOUND for an unserved path beneath a broadcast ([#13409](https://github.com/moq-dev/moq/pull/13409))
- *(moq-cli)* serve exactly the named broadcast from every gateway ([#13419](https://github.com/moq-dev/moq/pull/13419))
- *(moq-mux)* start TS exports at once and record variable-rate muxRate as 0 ([#13093](https://github.com/moq-dev/moq/pull/13093))
- *(hls)* bound live playlist windows by each track's max age ([#13365](https://github.com/moq-dev/moq/pull/13365))
- *(mux)* stream MKV export blocks in unknown-size clusters ([#13317](https://github.com/moq-dev/moq/pull/13317))
- *(cli,relay)* apply a grant in moq --listen through the relay's code ([#13310](https://github.com/moq-dev/moq/pull/13310))
- *(mux)* end a TS export cleanly under a route that serves no catalog ([#13183](https://github.com/moq-dev/moq/pull/13183))
- *(video,cli,docs)* gate kodecs-h264 encode, split import raw, and clean up docs ([#13278](https://github.com/moq-dev/moq/pull/13278))
- *(watch,hang)* 0.22 audit reverts, moq-watch _test gate, and Thumbnail Track.Range alignment ([#13273](https://github.com/moq-dev/moq/pull/13273))
- *(cli)* give every broadcast path its own recording folder ([#13234](https://github.com/moq-dev/moq/pull/13234))
- *(cli)* keep imported media cached for its --max-age ([#13166](https://github.com/moq-dev/moq/pull/13166))
- *(webrtc,hls)* keep FFmpeg WHIP in sync, and test broadcast transcodes end to end ([#13123](https://github.com/moq-dev/moq/pull/13123))
- *(net,cli)* withhold broadcasts outside the publish grant instead of closing the session ([#13071](https://github.com/moq-dev/moq/pull/13071))
- *(play)* fail moq play to files when a track is cut short ([#13002](https://github.com/moq-dev/moq/pull/13002))
- *(moq-mux)* declare TS passthrough stitch seams ahead of the replacement ([#12967](https://github.com/moq-dev/moq/pull/12967))
- *(video)* stop encoding unwatched simulcast rungs in Producer::write ([#12860](https://github.com/moq-dev/moq/pull/12860))
- *(tokio)* keep log lines after a refused level check, and name the failing RTSP session ([#12896](https://github.com/moq-dev/moq/pull/12896))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(cli,bench)* split the CLI guide per verb and the bench README per suite ([#14163](https://github.com/moq-dev/moq/pull/14163))
- *(cli)* prove the passthrough recording ends on paused time ([#14136](https://github.com/moq-dev/moq/pull/14136))
- *(cli)* publish the grant export's clip as the export writes media ([#14123](https://github.com/moq-dev/moq/pull/14123))
- *(cli)* keep host memory pressure out of the --max-age test ([#14115](https://github.com/moq-dev/moq/pull/14115))
- consolidate the hls, kixel-net, cli, archive and stats tests ([#13951](https://github.com/moq-dev/moq/pull/13951))
- Bounded automatic playback delay in Rust and CLI ([#14000](https://github.com/moq-dev/moq/pull/14000))
- *(deps)* drop wiremock, tower-http 0.7, and the direct chrono dev-dependency ([#14013](https://github.com/moq-dev/moq/pull/14013))
- *(cli,relay)* check the CLI and relay docs against their specs and routes ([#14008](https://github.com/moq-dev/moq/pull/14008))
- Preserve catalog entries on clean shutdown in RTSP ingest and libmoq ([#13995](https://github.com/moq-dev/moq/pull/13995))
- Cap catalog-driven MPEG-TS export padding to a host ceiling ([#13959](https://github.com/moq-dev/moq/pull/13959))
- Consolidate and speed up moq-relay and moq-cli integration suites ([#13936](https://github.com/moq-dev/moq/pull/13936))
- *(cli)* change the adapt test's link from observed frames ([#13916](https://github.com/moq-dev/moq/pull/13916))
- align QMux datagrams, --max-age help, and relay README with the code ([#13871](https://github.com/moq-dev/moq/pull/13871))
- *(cli)* parse arguments before starting Tokio or rustls and size runtime per verb ([#13842](https://github.com/moq-dev/moq/pull/13842))
- *(net,tokio,relay)* gate the unreleased kixel APIs behind _kixel ([#13766](https://github.com/moq-dev/moq/pull/13766))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- *(ts)* grade TS arrival on simulated time ([#13603](https://github.com/moq-dev/moq/pull/13603))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- *(cli)* publish the grant tests' clip once their viewer has joined ([#13575](https://github.com/moq-dev/moq/pull/13575))
- *(hls,mux,cli)* keep per-rendition work linear in a catalog ([#13326](https://github.com/moq-dev/moq/pull/13326))
- *(cli)* give the short grant import a file as stdin ([#13360](https://github.com/moq-dev/moq/pull/13360))
- Revert unreleased echo bitrate adaptation and deprecate 0.22 .echo APIs ([#13222](https://github.com/moq-dev/moq/pull/13222))
- *(cli)* kill the publisher in the export drop tests, now that Ctrl-C finishes it ([#13153](https://github.com/moq-dev/moq/pull/13153))
- *(moq-video)* note the default software H.264 fallback in the migration guides ([#13107](https://github.com/moq-dev/moq/pull/13107))
- *(cli)* print relay and client logs when an identities test fails ([#13048](https://github.com/moq-dev/moq/pull/13048))
- Static Hang catalogs and eager hinted sync.interval in moq-mux and @moq/publish ([#12313](https://github.com/moq-dev/moq/pull/12313))
- Add device-independent headless Y4M/WAV I/O and listener bandwidth adaptation to moq CLI ([#12736](https://github.com/moq-dev/moq/pull/12736))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- Cooperatively stop moq import on Ctrl-C/SIGTERM and finish active tracks ([#12496](https://github.com/moq-dev/moq/pull/12496))

### Added

- `moq import webrtc --listen` and `moq export webrtc --listen` take `--max-sessions` (`MOQ_WEBRTC_MAX_SESSIONS`), past which offers are answered 503.
- `moq play --output-audio-channels <mono|stereo>` sets the channels of the `--output-audio` file, stereo by default.
- `moq play --metrics` records monotonic times (`at`) beside the wall ones, the peer's `peer_implementation`, and the file audio's `skips`, `trimmed`, `underruns`, and `accelerated`.
- `moq import raw --audio-kind <music|voice>` picks how the audio is encoded, `music` by default.
- A `--listen` publisher's `--report` carries the lowest send estimate among its viewers' sessions in `transport.rate`.
- `moq play --lookahead <duration>` plays media published faster than real time, such as a text-to-speech burst, from its start at normal speed.
- `moq export hls --low-latency` serves live playlists as Low-Latency HLS. Without it they stay classic HLS. A CDN in front must key playlists by the full query.
- A `--listen` publisher's encoders follow the lowest send estimate among the sessions it publishes to, so they back off for a congested subscriber instead of encoding at a fixed rate.
- `moq import raw --video-file <Y4M> --audio-file <WAV>` paces raw files into the encoders in real time, with `--rendition`, `--bitrate`, `--demand`, and bandwidth adaptation as for devices, finishing at the end of the files (`--linger` allowed) or starting over with `--loop` (video encoding requires an available hardware encoder or a build with `openh264` or `kodecs-h264-encode`). `moq play --output-video <Y4M> --output-audio <WAV>` plays into files instead of a window and speaker, scaling every rendition playback switches to onto one Y4M size, and `--metrics` then writes a line per presented picture, with the size it was decoded at, and a manifest of the transport, renditions, codecs, and decoders that played. Both need no device and are in every default build.
- `moq transcode --rung` accepts released `size:bitrate` rungs and explicit comma-separated `key=value` pairs for codec and frame-rate extensions, such as `--rung size=1080,bitrate=8000000,codec=h264` or `--rung size=720,bitrate=2500000,fps=30`.
- `moq auth sessions` and `moq auth revalidate` take `--identity`, the peer an embedder's transport verified.
- Bare `--display` (Wayland) and bare `--window` keep the system portal's restore token in `$XDG_STATE_HOME/moq/portal/`, so a source picked in an earlier run reopens without the picker on a compositor that keeps grants.
- `--app-audio` works on macOS, by the bundle identifier `moq devices` lists.
- `--system-audio` and `--app-audio` work on Linux with the `pipewire` feature, and `moq devices` lists the applications `--app-audio` can capture there.
- `moq import mp4` publishes a regular MP4 from stdin, with its `moov` before or after its media, as `import fmp4` does a fragmented one.

### Changed

- The WebRTC gateways are ICE-lite and never contact the addresses in an offer. The default UDP bind advertises loopback and the host's routed addresses so local Firefox and LAN peers can connect without `--public-addr`.
- `moq export fmp4`, `mp4`, `h264`, and `h265` read from the start by default: a whole recording, however long its server has been up, or a live broadcast from the oldest group still held. Pass `--max-delay 500ms` for the previous default, a live join that skips stale groups.
- `moq export mkv` and `flv` read from the start by default too, as fast as the media arrives, with audio and video interleaved in decode order. Pass `--delay 500ms`, or more than the source's declared `delay + jitter`, for the previous paced live output.
- The HLS recorder rewrites its master playlist only when a rendition it lists changes, not after every segment.

### Fixed

- `moq export archive` percent-encodes uppercase letters and a trailing dot or space in recording folder names, so every broadcast path has a folder of its own on any store, and logs each recording's replay URL. A path with either starts a new folder after upgrading; older recordings replay from their old one.
- `moq auth sessions` and `moq auth revalidate` keep a filter already in `--internal-url` alongside their flags, instead of dropping it.
- `moq play` to files exits with an error, keeping what it decoded, when a track fails before its end, instead of reporting success.
- `moq play` no longer drops the rest of a video group after a stall when no later keyframe has arrived: it catches up through the group, so the end of a clip is shown.

## [0.22.11](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.10...moq-cli-v0.22.11) - 2026-12-26

### Other

- updated the following local packages: hang, moq-mux, moq-hls, moq-webrtc, moq-audio, moq-video, moq-rtmp, moq-rtsp, moq-srt, moq-transcode

## [0.22.10](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.9...moq-cli-v0.22.10) - 2026-12-25

### Other

- updated the following local packages: moq-mux, moq-video, moq-hls, moq-rtmp, moq-audio, moq-rtsp, moq-srt, moq-transcode, moq-webrtc

## [0.22.9](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.8...moq-cli-v0.22.9) - 2026-12-24

### Other

- update Cargo.lock dependencies

## [0.22.8](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.7...moq-cli-v0.22.8) - 2026-12-24

### Other

- update Cargo.lock dependencies

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.6...moq-cli-v0.22.7) - 2026-12-22

### Other

- updated the following local packages: moq-mux, moq-audio, moq-video, moq-hls, moq-rtmp, moq-rtsp, moq-srt, moq-transcode, moq-webrtc

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.5...moq-cli-v0.22.6) - 2026-12-22

### Other

- update Cargo.lock dependencies

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.4...moq-cli-v0.22.5) - 2026-12-20

### Added

- `moq transcode --rung` accepts released `size:bitrate` rungs and explicit comma-separated `key=value` pairs for codec and frame-rate extensions, such as `--rung size=1080,bitrate=8000000,codec=h264` or `--rung size=720,bitrate=2500000,fps=30`.
- `moq auth sessions` and `moq auth revalidate` take `--identity`, the peer an embedder's transport verified.
- Bare `--display` (Wayland) and bare `--window` keep the system portal's restore token in `$XDG_STATE_HOME/moq/portal/`, so a source picked in an earlier run reopens without the picker on a compositor that keeps grants.
- `--system-audio` and `--app-audio` work on Linux with the `pipewire` feature, and `moq devices` lists the applications `--app-audio` can capture there.
- `moq import mp4` publishes a regular MP4 from stdin, with its `moov` before or after its media, as `import fmp4` does a fragmented one.

### Fixed

- `moq auth sessions` and `moq auth revalidate` keep a filter already in `--internal-url` alongside their flags, instead of dropping it.

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.3...moq-cli-v0.22.4) - 2026-12-13

### Other

- updated the following local packages: moq-net, moq-json, hang, moq-mux, moq-tokio, moq-audio, moq-video, moq-hls, moq-archive, moq-auth, moq-relay, moq-rtmp, moq-rtsp, moq-srt, moq-transcode, moq-webrtc

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.2...moq-cli-v0.22.3) - 2026-12-11

### Other

- update Cargo.lock dependencies

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.1...moq-cli-v0.22.2) - 2026-12-08

### Other

- update Cargo.lock dependencies

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-cli-v0.22.0...moq-cli-v0.22.1) - 2026-12-07

### Other

- updated the following local packages: moq-mux, moq-audio, moq-video, moq-hls, moq-rtmp, moq-rtsp, moq-srt, moq-transcode, moq-webrtc

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.20...moq-cli-v0.22.0) - 2026-12-06

### Changed

- `moq --listen` bounds auth admission by the listener's `--listen-timeout` handshake deadline instead of a fixed ten seconds.

### Fixed

- A debug build of `moq` no longer overflows Windows's 1 MiB main-thread stack running `import capture` or a listening stdin import.

## [0.14.20](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.19...moq-cli-v0.14.20) - 2026-12-02

### Other

- update Cargo.lock dependencies

## [0.14.19](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.18...moq-cli-v0.14.19) - 2026-12-01

### Other

- updated the following local packages: moq-video, moq-transcode

## [0.14.18](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.17...moq-cli-v0.14.18) - 2026-11-23

### Fixed

- *(cli)* install the shutdown signal handlers before serving

### Other

- *(cli)* the signal handlers precede the stage listeners, not every bind

## [0.14.17](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.16...moq-cli-v0.14.17) - 2026-11-15

### Other

- update Cargo.lock dependencies

## [0.14.16](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.15...moq-cli-v0.14.16) - 2026-11-11

### Other

- updated the following local packages: moq-tokio, hang, moq-mux, moq-audio, moq-video, moq-hls, moq-relay, moq-rtc, moq-rtmp, moq-srt, moq-transcode

## [0.14.15](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.14...moq-cli-v0.14.15) - 2026-11-08

### Other

- updated the following local packages: hang, moq-mux, moq-tokio, moq-audio, moq-video, moq-hls, moq-relay, moq-rtc, moq-rtmp, moq-srt, moq-transcode

## [0.14.14](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.13...moq-cli-v0.14.14) - 2026-11-06

### Other

- update Cargo.lock dependencies

## [0.14.13](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.12...moq-cli-v0.14.13) - 2026-11-05

### Other

- updated the following local packages: moq-relay, hang, moq-mux, moq-tokio, moq-audio, moq-video, moq-hls, moq-rtc, moq-rtmp, moq-srt, moq-transcode

## [0.14.12](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.11...moq-cli-v0.14.12) - 2026-11-03

### Other

- update Cargo.lock dependencies

## [0.14.11](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.10...moq-cli-v0.14.11) - 2026-11-03

### Other

- updated the following local packages: moq-mux, moq-tokio, moq-auth, moq-relay, moq-rtmp, hang, moq-audio, moq-video, moq-hls, moq-rtc, moq-srt, moq-transcode

## [0.14.10](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.9...moq-cli-v0.14.10) - 2026-10-30

### Other

- updated the following local packages: moq-mux, moq-tokio, moq-relay, hang, moq-audio, moq-video, moq-hls, moq-rtc, moq-rtmp, moq-srt, moq-transcode

## [0.14.9](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.8...moq-cli-v0.14.9) - 2026-10-28

### Other

- update Cargo.lock dependencies

## [0.14.8](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.7...moq-cli-v0.14.8) - 2026-10-22

### Other

- update Cargo.lock dependencies

## [0.14.7](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.6...moq-cli-v0.14.7) - 2026-10-16

### Other

- updated the following local packages: hang, moq-mux, moq-tokio, moq-audio, moq-video, moq-hls, moq-relay, moq-rtc, moq-rtmp, moq-srt, moq-transcode

## [0.14.6](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.5...moq-cli-v0.14.6) - 2026-10-16

### Fixed

- *(cli)* exit after shutdown with an open stdin writer

## [0.14.5](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.4...moq-cli-v0.14.5) - 2026-10-14

### Other

- updated the following local packages: hang, moq-mux, moq-tokio, moq-audio, moq-video, moq-hls, moq-relay, moq-rtc, moq-rtmp, moq-srt, moq-transcode

## [0.14.4](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.3...moq-cli-v0.14.4) - 2026-10-13

### Other

- updated the following local packages: hang, moq-mux, moq-tokio, moq-audio, moq-video, moq-hls, moq-relay, moq-rtc, moq-rtmp, moq-srt, moq-transcode

## [0.14.3](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.2...moq-cli-v0.14.3) - 2026-10-11

### Other

- update Cargo.lock dependencies

## [0.14.2](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.1...moq-cli-v0.14.2) - 2026-10-06

### Other

- updated the following local packages: moq-tokio, moq-relay, moq-rtc

## [0.14.1](https://github.com/moq-dev/moq/compare/moq-cli-v0.14.0...moq-cli-v0.14.1) - 2026-10-05

### Other

- updated the following local packages: moq-relay, hang, moq-mux, moq-tokio, moq-audio, moq-video, moq-hls, moq-rtc, moq-rtmp, moq-srt, moq-transcode

## [0.14.0](https://github.com/moq-dev/moq/compare/moq-cli-v0.13.0...moq-cli-v0.14.0) - 2026-10-03

### Added

- *(mux)* report each TS elementary stream's access units at export ([#4577](https://github.com/moq-dev/moq/pull/4577))

### Fixed

- *(relay)* [**breaking**] remove cluster gossip discovery ([#4601](https://github.com/moq-dev/moq/pull/4601))

## [0.13.0](https://github.com/moq-dev/moq/compare/moq-cli-v0.12.8...moq-cli-v0.13.0) - 2026-09-30

### Added

- *(srt)* select a program of a multi-program feed ([#4569](https://github.com/moq-dev/moq/pull/4569))
- *(cli)* linger export ts across a broadcast that leaves and returns ([#4504](https://github.com/moq-dev/moq/pull/4504))
- *(ts)* import one program of a multiplex, or each as its own broadcast ([#4505](https://github.com/moq-dev/moq/pull/4505))
- *(srt)* log the TS importer's per-stream counters on ingest ([#4506](https://github.com/moq-dev/moq/pull/4506))
- *(mux)* report every TS elementary stream's access units and quiet time ([#4502](https://github.com/moq-dev/moq/pull/4502))
- *(net)* drain queued stream data before a graceful close ([#4430](https://github.com/moq-dev/moq/pull/4430))

### Fixed

- *(cli)* refuse every MoQ-side flag a verb never reads ([#4419](https://github.com/moq-dev/moq/pull/4419))
- *(cli)* refuse a client CA under --auth-public on a listener ([#4364](https://github.com/moq-dev/moq/pull/4364))
- *(cli)* schedule play decode by the earliest owed picture ([#4374](https://github.com/moq-dev/moq/pull/4374))
- *(auth)* [**breaking**] restore 0.14 auth parity ([#4319](https://github.com/moq-dev/moq/pull/4319))

### Other

- flush quiet audio in the documented ffmpeg MPEG-TS line ([#4514](https://github.com/moq-dev/moq/pull/4514))

## [0.12.8](https://github.com/moq-dev/moq/compare/moq-cli-v0.12.7...moq-cli-v0.12.8) - 2026-09-27

### Fixed

- *(auth)* root public and mTLS rules at / ([#4318](https://github.com/moq-dev/moq/pull/4318))
- *(cli)* close the relay connection on SIGINT and SIGTERM ([#4287](https://github.com/moq-dev/moq/pull/4287))
- *(cli)* finish the catalog at stdin EOF ([#4303](https://github.com/moq-dev/moq/pull/4303))

## [0.12.7](https://github.com/moq-dev/moq/compare/moq-cli-v0.12.6...moq-cli-v0.12.7) - 2026-09-26

### Fixed

- *(cli)* keep delayed playback at the live edge ([#4241](https://github.com/moq-dev/moq/pull/4241))

## [0.12.6](https://github.com/moq-dev/moq/compare/moq-cli-v0.12.5...moq-cli-v0.12.6) - 2026-09-26

### Other

- updated the following local packages: moq-video, moq-auth, hang, moq-mux, moq-tokio, moq-audio, moq-hls, moq-relay, moq-rtc, moq-rtmp, moq-srt, moq-transcode

## [0.12.5](https://github.com/moq-dev/moq/compare/moq-cli-v0.12.4...moq-cli-v0.12.5) - 2026-09-25

### Other

- updated the following local packages: moq-mux, moq-tokio, moq-audio, moq-video, moq-auth, hang, moq-hls, moq-relay, moq-rtc, moq-rtmp, moq-srt, moq-transcode

## [0.12.4](https://github.com/moq-dev/moq/compare/moq-cli-v0.12.3...moq-cli-v0.12.4) - 2026-09-25

### Other

- updated the following local packages: hang, moq-mux, moq-tokio, moq-audio, moq-video, moq-hls, moq-relay, moq-rtc, moq-rtmp, moq-srt, moq-transcode

## [0.12.3](https://github.com/moq-dev/moq/compare/moq-cli-v0.12.2...moq-cli-v0.12.3) - 2026-09-25

### Added

- *(cli)* add `moq fetch` to read one group of a track ([#3965](https://github.com/moq-dev/moq/pull/3965))

### Fixed

- *(net)* a broadcast exists only while announced ([#4021](https://github.com/moq-dev/moq/pull/4021))

### Other

- ship the moq-cli crate as moq on Docker, Nix, and winget ([#4030](https://github.com/moq-dev/moq/pull/4030))

## [0.12.2](https://github.com/moq-dev/moq/compare/moq-cli-v0.12.1...moq-cli-v0.12.2) - 2026-09-24

### Added

- *(moq-video)* capture cameras through PipeWire ([#4022](https://github.com/moq-dev/moq/pull/4022))

### Fixed

- *(cli)* play a retired audio rendition's tail alongside its replacement ([#3966](https://github.com/moq-dev/moq/pull/3966))

## [0.12.1](https://github.com/moq-dev/moq/compare/moq-cli-v0.12.0...moq-cli-v0.12.1) - 2026-09-23

### Fixed

- *(ci)* repair nightly builds hidden behind the first failure ([#3956](https://github.com/moq-dev/moq/pull/3956))

## [0.12.0](https://github.com/moq-dev/moq/compare/moq-cli-v0.11.2...moq-cli-v0.12.0) - 2026-09-23

### Added

- *(video)* fork v4l in-tree with checked-in V4L2 bindings ([#3867](https://github.com/moq-dev/moq/pull/3867))
- preserve video capture timing ([#3849](https://github.com/moq-dev/moq/pull/3849))
- *(moq-mux)* record the TS mux rate and pad export to it ([#3831](https://github.com/moq-dev/moq/pull/3831))
- *(gateway)* [**breaking**] align embedding APIs ([#3818](https://github.com/moq-dev/moq/pull/3818))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(hang)* [**breaking**] unify catalog APIs ([#3813](https://github.com/moq-dev/moq/pull/3813))
- *(relay)* push a re-check to live sessions ([#3778](https://github.com/moq-dev/moq/pull/3778))
- *(auth)* [**breaking**] one type per contract concept ([#3776](https://github.com/moq-dev/moq/pull/3776))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(net)* [**breaking**] announce prefixes on every wire; consumers read paths ([#3770](https://github.com/moq-dev/moq/pull/3770))
- *(tokio)* [**breaking**] settle moq-tokio names under their modules ([#3745](https://github.com/moq-dev/moq/pull/3745))
- *(auth)* [**breaking**] the lease reports what it ended with, and the relay Lease owns the recheck ([#3739](https://github.com/moq-dev/moq/pull/3739))
- *(relay)* [**breaking**] public modules and typed cluster peer config ([#3670](https://github.com/moq-dev/moq/pull/3670))
- *(net)* [**breaking**] scope origins with pattern unions ([#3672](https://github.com/moq-dev/moq/pull/3672))
- *(hang)* [**breaking**] one continuous broadcast clock at the catalog root ([#3675](https://github.com/moq-dev/moq/pull/3675))
- [**breaking**] refuse released spellings and drop unused deprecated APIs ([#3719](https://github.com/moq-dev/moq/pull/3719))
- *(drafts)* specify the MPEG-TS catalog extension and carry it over MSF ([#3720](https://github.com/moq-dev/moq/pull/3720))
- *(relay)* admit every session through a moq-auth lease ([#3688](https://github.com/moq-dev/moq/pull/3688))
- *(auth)* moq auth serve is the reference auth server ([#3686](https://github.com/moq-dev/moq/pull/3686))
- *(auth)* moq-auth and @moq/auth own the contract and the token ([#3684](https://github.com/moq-dev/moq/pull/3684))
- *(net)* [**breaking**] advertise wildcard routes with Pattern events ([#3649](https://github.com/moq-dev/moq/pull/3649))
- *(relay)* mesh CLI and relay LAN peers through Cluster ([#3648](https://github.com/moq-dev/moq/pull/3648))
- *(tokio)* [**breaking**] partition LAN discovery by application ([#3621](https://github.com/moq-dev/moq/pull/3621))
- *(mux)* passthrough imports reserve peak-hold bitrate ([#3617](https://github.com/moq-dev/moq/pull/3617))
- *(relay)* merge config with recorded provenance ([#3587](https://github.com/moq-dev/moq/pull/3587))
- *(cli)* accept several adaptive import stages on one connection ([#3578](https://github.com/moq-dev/moq/pull/3578))
- *(hang)* [**breaking**] empty frames close the previous frame's duration ([#3575](https://github.com/moq-dev/moq/pull/3575))
- *(cli)* a real playout clock for moq play, with a --delay offset ([#3528](https://github.com/moq-dev/moq/pull/3528))

### Fixed

- *(json)* [**breaking**] fallible modify(), abort the track when a dropped edit fails ([#3644](https://github.com/moq-dev/moq/pull/3644))
- *(moq-mux)* [**breaking**] make an fMP4 export fragment a group, on every track ([#3573](https://github.com/moq-dev/moq/pull/3573))

### Other

- *(rs)* report the crate version, drop the git-describe build scripts ([#3912](https://github.com/moq-dev/moq/pull/3912))
- *(video)* [**breaking**] separate decoder output from subscription policy ([#3875](https://github.com/moq-dev/moq/pull/3875))
- Report dropped playback sample frames ([#3845](https://github.com/moq-dev/moq/pull/3845))
- *(audio)* [**breaking**] separate configuration contracts ([#3843](https://github.com/moq-dev/moq/pull/3843))
- *(audio)* [**breaking**] expose demand without track authority ([#3842](https://github.com/moq-dev/moq/pull/3842))
- Make media backends optional ([#3839](https://github.com/moq-dev/moq/pull/3839))
- *(net)* [**breaking**] name path roles without new types ([#3826](https://github.com/moq-dev/moq/pull/3826))
- *(quic)* [**breaking**] keep only the noq backend ([#3811](https://github.com/moq-dev/moq/pull/3811))
- *(tokio)* make API shapes type-safe ([#3816](https://github.com/moq-dev/moq/pull/3816))
- Merge origin/main into dev
- Merge remote-tracking branch 'origin/dev' into merge-main-into-dev-20260914
- merge main into dev
- merge main into dev
- merge main into dev
- merge main into dev

### Breaking

- `--listen` needs `--auth-url` or `--auth-public`; a listener admits sessions through the same lease as moq-relay instead of accepting everyone.
- `moq token` is `moq auth`, with `serve` answering the auth contract.

### Added

- `moq auth sessions` and `moq auth revalidate` list or nudge live sessions on a relay's internal listener
- `--cluster-lan-app` names the DNS-SD application the LAN mesh advertises under
- `--cluster-connect`, `--cluster-connect-api`, `--cluster-node`, `--cluster-mesh`, `--cluster-token`, `--cluster-id`, and `--cluster-tier` match `moq-relay`

### Changed

- `--cluster-lan` uses the relay's Cluster; a CLI process and a relay on the same LAN mesh with each other
- MSRV is 1.95, matching `moq-relay` (sysinfo 0.39)

### Fixed

- `--cluster-connect` and `--cluster-connect-api` count as a MoQ side
- local verbs refuse the WAN `--cluster-*` flags
- HTTP `--cluster-connect-api` attaches client TLS so the CLI can fetch the peer list

## [0.11.2](https://github.com/moq-dev/moq/compare/moq-cli-v0.11.1...moq-cli-v0.11.2) - 2026-09-17

### Other

- update Cargo.lock dependencies

## [0.11.1](https://github.com/moq-dev/moq/compare/moq-cli-v0.11.0...moq-cli-v0.11.1) - 2026-09-13

### Fixed

- *(moq-video,moq-audio)* open a decoder at the live edge ([#3565](https://github.com/moq-dev/moq/pull/3565))

## [0.11.0](https://github.com/moq-dev/moq/compare/moq-cli-v0.10.0...moq-cli-v0.11.0) - 2026-09-09

### Added

- *(moq-transcode)* [**breaking**] validate and order the output ladder ([#3447](https://github.com/moq-dev/moq/pull/3447))
- *(moq-video)* add the V4L2 stateful M2M hardware encoder and decoder ([#3332](https://github.com/moq-dev/moq/pull/3332))
- *(moq-mux)* count and log MPEG-TS audio resyncs ([#3372](https://github.com/moq-dev/moq/pull/3372))
- *(audio,video)* compile the device, render, and VAAPI code by default ([#3353](https://github.com/moq-dev/moq/pull/3353))

### Fixed

- *(mux)* refuse an fMP4 fragment whose decode time doesn't advance ([#3495](https://github.com/moq-dev/moq/pull/3495))
- *(moq-mux)* recover buffered TS output after a rewind ([#3375](https://github.com/moq-dev/moq/pull/3375))
- *(transcode)* follow a source resolution change with the ladder ([#3381](https://github.com/moq-dev/moq/pull/3381))
- *(moq-mux)* slice the TS export on the PCR grid ([#3351](https://github.com/moq-dev/moq/pull/3351))
- *(moq-audio)* treat a media gap as a hole rather than a splice ([#3386](https://github.com/moq-dev/moq/pull/3386))
- *(moq-native)* stop logging credentials in relay URLs and RTMP stream keys ([#3379](https://github.com/moq-dev/moq/pull/3379))

### Other

- take every feature that needs a library or libclang at build time off the defaults ([#3464](https://github.com/moq-dev/moq/pull/3464))
- *(quest)* plan the abort guard, an advisory quest gate, and what the echo-delay test already establishes ([#3466](https://github.com/moq-dev/moq/pull/3466))
- *(cli)* put the play module's tests in the merge gate ([#3461](https://github.com/moq-dev/moq/pull/3461))
- *(moq-audio,moq-cli)* assert publish_capture stays Send off macOS ([#3433](https://github.com/moq-dev/moq/pull/3433))

## [0.10.0](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.15...moq-cli-v0.10.0) - 2026-09-02

### Added

- *(moq-audio)* [**breaking**] reach devices through PipeWire or PulseAudio ([#3328](https://github.com/moq-dev/moq/pull/3328))
- *(moq-audio)* control microphone publication ([#3235](https://github.com/moq-dev/moq/pull/3235))

## [0.9.15](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.14...moq-cli-v0.9.15) - 2026-09-01

### Added

- *(video)* complete native screen capture ([#3244](https://github.com/moq-dev/moq/pull/3244))

### Fixed

- *(cli)* serve TCP and Unix listeners without QUIC ([#3149](https://github.com/moq-dev/moq/pull/3149))
- accept the reserved unknown Hop ID, and stop the cargo doc collision ([#3113](https://github.com/moq-dev/moq/pull/3113))

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.9.14](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.13...moq-cli-v0.9.14) - 2026-08-26

### Other

- updated the following local packages: moq-mux, moq-native, moq-video, moq-rtmp, moq-srt, hang, moq-audio, moq-hls, moq-rtc, moq-transcode

## [0.9.13](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.12...moq-cli-v0.9.13) - 2026-08-24

### Added

- *(audio)* decode AAC-LC ([#2968](https://github.com/moq-dev/moq/pull/2968))

### Fixed

- *(moq-cli)* pace the TS stdout export on each frame's timestamp ([#3006](https://github.com/moq-dev/moq/pull/3006))

## [0.9.12](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.11...moq-cli-v0.9.12) - 2026-08-20

### Added

- *(video)* give the bindings the NVIDIA codecs, and warn when Auto falls to software ([#2950](https://github.com/moq-dev/moq/pull/2950))
- *(moq-net)* add Path::relative, replacing moq_transcode::source_reference ([#2906](https://github.com/moq-dev/moq/pull/2906))

## [0.9.11](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.10...moq-cli-v0.9.11) - 2026-08-14

### Added

- *(cli)* run multiple import/export stages over one connection ([#2809](https://github.com/moq-dev/moq/pull/2809))

### Fixed

- *(path)* resolve catalog references like URLs ([#2855](https://github.com/moq-dev/moq/pull/2855))
- *(net)* stop blocking connect on the initial announce set ([#2856](https://github.com/moq-dev/moq/pull/2856))

## [0.9.10](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.9...moq-cli-v0.9.10) - 2026-08-13

### Fixed

- *(release)* repair native package releases ([#2731](https://github.com/moq-dev/moq/pull/2731))

## [0.9.9](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.8...moq-cli-v0.9.9) - 2026-08-07

### Added

- *(cli)* add moq play ([#2697](https://github.com/moq-dev/moq/pull/2697))

## [0.9.8](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.7...moq-cli-v0.9.8) - 2026-08-06

### Added

- *(hang)* declare a configurable 30s retention on media tracks, and fix relayed cache misses ([#2615](https://github.com/moq-dev/moq/pull/2615))

### Fixed

- *(libmoq)* unbreak the Linux C link list, and make VAAPI opt-in ([#2669](https://github.com/moq-dev/moq/pull/2669))

## [0.9.7](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.6...moq-cli-v0.9.7) - 2026-08-05

### Added

- *(moq-video)* resize Direct3D11 textures on the GPU ([#2601](https://github.com/moq-dev/moq/pull/2601))

### Other

- *(rs)* clean up pedantic clippy warnings ([#2621](https://github.com/moq-dev/moq/pull/2621))

## [0.9.6](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.5...moq-cli-v0.9.6) - 2026-08-03

### Added

- *(cli)* add a `token` subcommand to moq-cli ([#2593](https://github.com/moq-dev/moq/pull/2593))

## [0.9.5](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.4...moq-cli-v0.9.5) - 2026-07-29

### Added

- *(net)* fail over across redundant publishers via per-peer route selection ([#2473](https://github.com/moq-dev/moq/pull/2473))

## [0.9.4](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.3...moq-cli-v0.9.4) - 2026-07-27

### Added

- *(cli)* add jemalloc heap profiling ([#2539](https://github.com/moq-dev/moq/pull/2539))

## [0.9.3](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.2...moq-cli-v0.9.3) - 2026-07-25

### Other

- update Cargo.lock dependencies

## [0.9.2](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.1...moq-cli-v0.9.2) - 2026-07-24

### Added

- *(capture)* enumerate Linux and Windows sources ([#2486](https://github.com/moq-dev/moq/pull/2486))
- *(native)* expose a qlog feature on moq-relay and moq-cli ([#2470](https://github.com/moq-dev/moq/pull/2470))

## [0.9.1](https://github.com/moq-dev/moq/compare/moq-cli-v0.9.0...moq-cli-v0.9.1) - 2026-07-23

### Other

- *(rust)* pin the toolchain and correct the MSRV claims ([#2462](https://github.com/moq-dev/moq/pull/2462))

## [0.9.0](https://github.com/moq-dev/moq/compare/moq-cli-v0.8.7...moq-cli-v0.9.0) - 2026-07-22

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))

### Other

- [**breaking**] pre-bump API polish across the release batch ([#2423](https://github.com/moq-dev/moq/pull/2423))
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
- Merge branch 'main' into dev

## [0.8.7](https://github.com/moq-dev/moq/compare/moq-cli-v0.8.6...moq-cli-v0.8.7) - 2026-07-18

### Other

- update Cargo.lock dependencies

## [0.8.6](https://github.com/moq-dev/moq/compare/moq-cli-v0.8.5...moq-cli-v0.8.6) - 2026-07-17

### Other

- updated the following local packages: moq-rtc

## [0.8.5](https://github.com/moq-dev/moq/compare/moq-cli-v0.8.4...moq-cli-v0.8.5) - 2026-07-16

### Other

- update Cargo.lock dependencies

## [0.8.4](https://github.com/moq-dev/moq/compare/moq-cli-v0.8.3...moq-cli-v0.8.4) - 2026-07-15

### Other

- rewrite export::Broadcaster as an owned poll-driven state machine ([#2258](https://github.com/moq-dev/moq/pull/2258))

## [0.8.3](https://github.com/moq-dev/moq/compare/moq-cli-v0.8.2...moq-cli-v0.8.3) - 2026-07-12

### Added

- *(moq-native)* add quic::Client/quic::Server transport config ([#2161](https://github.com/moq-dev/moq/pull/2161))

## [0.8.2](https://github.com/moq-dev/moq/compare/moq-cli-v0.8.1...moq-cli-v0.8.2) - 2026-07-09

### Added

- *(moq-rtmp,moq-srt)* less aggressive default egress latency ([#2118](https://github.com/moq-dev/moq/pull/2118))

## [0.8.1](https://github.com/moq-dev/moq/compare/moq-cli-v0.8.0...moq-cli-v0.8.1) - 2026-07-05

### Other

- update Cargo.lock dependencies

## [0.8.0](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.35...moq-cli-v0.8.0) - 2026-07-04

### Added

- *(moq-cli)* per-sink frame-drop latency for the export gateways ([#1998](https://github.com/moq-dev/moq/pull/1998))

### Other

- Move the connect URL and connect/serve loops into moq-native ([#2048](https://github.com/moq-dev/moq/pull/2048))
- [codex] configure moq-cli CORS origins ([#1996](https://github.com/moq-dev/moq/pull/1996))
- unified endpoint grammar (binary renamed to `moq`) ([#1985](https://github.com/moq-dev/moq/pull/1985))
- Add "--tls-generate" flag to examples ([#1959](https://github.com/moq-dev/moq/pull/1959))

## [0.7.35](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.34...moq-cli-v0.7.35) - 2026-06-30

### Added

- *(moq-srt)* bidirectional SRT/MPEG-TS gateway (+ timestamped ts::Export) ([#1915](https://github.com/moq-dev/moq/pull/1915))
- *(hang)* compressed catalog track (catalog.json.z) ([#1904](https://github.com/moq-dev/moq/pull/1904))

### Other

- *(deps)* bump the cargo group across 1 directory with 18 updates ([#1942](https://github.com/moq-dev/moq/pull/1942))
- [codex] Route HLS CLI import through moq-hls ([#1939](https://github.com/moq-dev/moq/pull/1939))
- Backport moq-mux to main (adapted to main's moq-net, no wire/API breaks) ([#1918](https://github.com/moq-dev/moq/pull/1918))

## [0.7.34](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.33...moq-cli-v0.7.34) - 2026-06-23

### Added

- *(catalog)* expose untyped catalog extensions via moq-ffi and libmoq ([#1886](https://github.com/moq-dev/moq/pull/1886))
- *(moq-cli)* wire verbatim MPEG-TS carriage through publish/subscribe ([#1842](https://github.com/moq-dev/moq/pull/1842))

### Other

- move moq-cli's TS verbatim coverage into moq-mux ([#1879](https://github.com/moq-dev/moq/pull/1879))

## [0.7.33](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.32...moq-cli-v0.7.33) - 2026-06-19

### Other

- update Cargo.lock dependencies

## [0.7.32](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.31...moq-cli-v0.7.32) - 2026-06-16

### Other

- Add FLV (Flash Video / RTMP) container support to moq-mux ([#1745](https://github.com/moq-dev/moq/pull/1745))
- Windows support: dual-stack IPv4/IPv6 sockets, setup.bat, and `just dev` ([#1732](https://github.com/moq-dev/moq/pull/1732))
- *(moq-cli)* remove the capture feature ([#1728](https://github.com/moq-dev/moq/pull/1728))

## [0.7.31](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.30...moq-cli-v0.7.31) - 2026-06-10

### Added

- *(moq-video,moq-cli)* webcam capture and publish ([#1669](https://github.com/moq-dev/moq/pull/1669))
- *(hang,json,moq-mux)* generic catalog with application extensions ([#1658](https://github.com/moq-dev/moq/pull/1658))

### Fixed

- *(moq-relay)* classify malformed auth-API JSON as an upstream 502

### Other

- Revert accidental commit 24d25604 (moq-native connect/reconnect refactor)
- *(moq-native)* migrate from anyhow to thiserror ([#1651](https://github.com/moq-dev/moq/pull/1651))

## [0.7.30](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.29...moq-cli-v0.7.30) - 2026-06-03

### Other

- add MPEG-TS (transport stream) import and export ([#1587](https://github.com/moq-dev/moq/pull/1587))

## [0.7.29](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.28...moq-cli-v0.7.29) - 2026-06-02

### Other

- update Cargo.lock dependencies

## [0.7.28](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.27...moq-cli-v0.7.28) - 2026-05-30

### Other

- route Android logs to logcat ([#1541](https://github.com/moq-dev/moq/pull/1541))

## [0.7.27](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.26...moq-cli-v0.7.27) - 2026-05-30

### Other

- update Cargo.lock dependencies

## [0.7.26](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.25...moq-cli-v0.7.26) - 2026-05-24

### Other

- update Cargo.lock dependencies

## [0.7.25](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.24...moq-cli-v0.7.25) - 2026-05-23

### Added

- Unified CMSF/Hang pipeline (cleanup of #1429) ([#1444](https://github.com/moq-dev/moq/pull/1444))

### Other

- Add Matroska/WebM import and export support ([#1438](https://github.com/moq-dev/moq/pull/1438))
- Auto-detect catalog format from broadcast name extension ([#1394](https://github.com/moq-dev/moq/pull/1394))

## [0.7.24](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.23...moq-cli-v0.7.24) - 2026-05-20

### Other

- rename moq-lite package to moq-net ([#1428](https://github.com/moq-dev/moq/pull/1428))

## [0.7.23](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.22...moq-cli-v0.7.23) - 2026-05-18

### Other

- update Cargo.lock dependencies

## [0.7.21](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.20...moq-cli-v0.7.21) - 2026-05-07

### Other

- moq-mux backport + dual-API cleanup ([#1341](https://github.com/moq-dev/moq/pull/1341))
- hop-based clustering ([#1322](https://github.com/moq-dev/moq/pull/1322))

## [0.7.20](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.19...moq-cli-v0.7.20) - 2026-04-20

### Other

- update Cargo.lock dependencies

## [0.7.19](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.18...moq-cli-v0.7.19) - 2026-04-19

### Other

- resolve DNS hostnames in --server-bind ([#1332](https://github.com/moq-dev/moq/pull/1332))

## [0.7.18](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.17...moq-cli-v0.7.18) - 2026-04-17

### Other

- update Cargo.lock dependencies

## [0.7.17](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.16...moq-cli-v0.7.17) - 2026-04-15

### Other

- Refactor publish stats logging to use structured logging ([#1290](https://github.com/moq-dev/moq/pull/1290))

## [0.7.16](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.15...moq-cli-v0.7.16) - 2026-04-11

### Other

- update Cargo.lock dependencies

## [0.7.15](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.14...moq-cli-v0.7.15) - 2026-04-09

### Other

- Clean up CLI publish stats output ([#1263](https://github.com/moq-dev/moq/pull/1263))
- Add import statistics tracking and reporting ([#1242](https://github.com/moq-dev/moq/pull/1242))
- Add automatic reconnection with exponential backoff ([#1246](https://github.com/moq-dev/moq/pull/1246))

## [0.7.14](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.13...moq-cli-v0.7.14) - 2026-04-07

### Other

- Switch Docker images from kixelated/ to moqdev/ ([#1234](https://github.com/moq-dev/moq/pull/1234))

## [0.7.13](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.12...moq-cli-v0.7.13) - 2026-03-31

### Other

- update Cargo.lock dependencies

## [0.7.12](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.11...moq-cli-v0.7.12) - 2026-03-25

### Other

- update Cargo.lock dependencies

## [0.7.11](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.10...moq-cli-v0.7.11) - 2026-03-16

### Other

- update Cargo.lock dependencies

## [0.7.10](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.9...moq-cli-v0.7.10) - 2026-03-13

### Other

- Uniffi async objects ([#1071](https://github.com/moq-dev/moq/pull/1071))
- Set MSRV to 1.85 (edition 2024) ([#1083](https://github.com/moq-dev/moq/pull/1083))

## [0.7.8](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.7...moq-cli-v0.7.8) - 2026-03-03

### Other

- Rename `moq` binary to `moq-cli` ([#1023](https://github.com/moq-dev/moq/pull/1023))
- Add moq-msf crate for MSF catalog support ([#993](https://github.com/moq-dev/moq/pull/993))
- Replace tokio::sync::watch with custom Producer/Subscriber ([#996](https://github.com/moq-dev/moq/pull/996))

## [0.7.7](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.6...moq-cli-v0.7.7) - 2026-02-12

### Other

- (AI) Add support for quiche to moq-native ([#928](https://github.com/moq-dev/moq/pull/928))

## [0.7.6](https://github.com/moq-dev/moq/compare/moq-cli-v0.7.5...moq-cli-v0.7.6) - 2026-02-09

### Other

- update Cargo.lock dependencies

## [0.7.5](https://github.com/moq-dev/moq/compare/hang-cli-v0.7.4...hang-cli-v0.7.5) - 2026-02-03

### Other

- Remove Produce struct and simplify API ([#875](https://github.com/moq-dev/moq/pull/875))
- CMAF passthrough attempt v3 ([#867](https://github.com/moq-dev/moq/pull/867))

## [0.7.4](https://github.com/moq-dev/moq/compare/hang-cli-v0.7.3...hang-cli-v0.7.4) - 2026-01-24

### Other

- Add a builder pattern for constructing clients/servers ([#862](https://github.com/moq-dev/moq/pull/862))
- upgrade to Rust edition 2024 ([#838](https://github.com/moq-dev/moq/pull/838))

## [0.7.3](https://github.com/moq-dev/moq/compare/hang-cli-v0.7.2...hang-cli-v0.7.3) - 2026-01-10

### Added

- iroh support ([#794](https://github.com/moq-dev/moq/pull/794))

### Other

- support WebSocket fallback for clients ([#812](https://github.com/moq-dev/moq/pull/812))
- Include sd-notify only on unix ([#807](https://github.com/moq-dev/moq/pull/807))
- Fix a rustls panic causing the HTTPS server to not work. ([#804](https://github.com/moq-dev/moq/pull/804))
- Certificate reloading ([#774](https://github.com/moq-dev/moq/pull/774))

## [0.7.2](https://github.com/moq-dev/moq/compare/hang-cli-v0.7.1...hang-cli-v0.7.2) - 2025-12-19

### Other

- Add HLS import module ([#789](https://github.com/moq-dev/moq/pull/789))

## [0.7.1](https://github.com/moq-dev/moq/compare/hang-cli-v0.7.0...hang-cli-v0.7.1) - 2025-12-18

### Other

- updated the following local packages: hang

## [0.7.0](https://github.com/moq-dev/moq/compare/hang-cli-v0.6.1...hang-cli-v0.7.0) - 2025-11-26

### Other

- update Cargo.lock dependencies

## [0.6.0](https://github.com/moq-dev/moq/compare/hang-cli-v0.2.11...hang-cli-v0.6.0) - 2025-10-25

### Other

- Fix an arg collision with --tls-root and --cluster-root ([#637](https://github.com/moq-dev/moq/pull/637))
- Add systemd notify support ([#634](https://github.com/moq-dev/moq/pull/634))

## [0.2.11](https://github.com/moq-dev/moq/compare/hang-cli-v0.2.10...hang-cli-v0.2.11) - 2025-10-18

### Added

- *(hang)* add support for annexb import ([#611](https://github.com/moq-dev/moq/pull/611))

### Other

- Use MaybeSend and MaybeSync for WASM compatibility ([#615](https://github.com/moq-dev/moq/pull/615))

## [0.2.10](https://github.com/moq-dev/moq/compare/hang-cli-v0.2.9...hang-cli-v0.2.10) - 2025-09-05

### Added

- *(moq-native)* support raw QUIC sessions with `moql://` URLs ([#578](https://github.com/moq-dev/moq/pull/578))

## [0.2.9](https://github.com/moq-dev/moq/compare/hang-cli-v0.2.8...hang-cli-v0.2.9) - 2025-09-04

### Other

- update Cargo.lock dependencies

## [0.2.7](https://github.com/moq-dev/moq/compare/hang-cli-v0.2.6...hang-cli-v0.2.7) - 2025-09-04

### Other

- Add WebSocket fallback support ([#570](https://github.com/moq-dev/moq/pull/570))

## [0.2.6](https://github.com/moq-dev/moq/compare/hang-cli-v0.2.5...hang-cli-v0.2.6) - 2025-08-21

### Other

- update Cargo.lock dependencies

## [0.2.5](https://github.com/moq-dev/moq/compare/hang-cli-v0.2.4...hang-cli-v0.2.5) - 2025-08-12

### Other

- Support an array of authorized paths ([#536](https://github.com/moq-dev/moq/pull/536))
- Revamp the Producer/Consumer API for moq_lite ([#516](https://github.com/moq-dev/moq/pull/516))
- Less verbose errors, using % instead of ? ([#521](https://github.com/moq-dev/moq/pull/521))

## [0.2.4](https://github.com/moq-dev/moq/compare/hang-cli-v0.2.3...hang-cli-v0.2.4) - 2025-07-31

### Other

- update Cargo.lock dependencies

## [0.2.1](https://github.com/moq-dev/moq/compare/hang-cli-v0.2.0...hang-cli-v0.2.1) - 2025-07-22

### Other

- Add an ANNOUNCE_INIT message. ([#483](https://github.com/moq-dev/moq/pull/483))
- Reject WebTransport connections early ([#479](https://github.com/moq-dev/moq/pull/479))
- The root shouldn't announce itself. ([#473](https://github.com/moq-dev/moq/pull/473))

## [0.1.10](https://github.com/moq-dev/moq/compare/hang-cli-v0.1.9...hang-cli-v0.1.10) - 2025-07-19

### Other

- Revamp connection URLs, broadcast paths, and origins ([#472](https://github.com/moq-dev/moq/pull/472))

## [0.1.9](https://github.com/moq-dev/moq/compare/hang-cli-v0.1.8...hang-cli-v0.1.9) - 2025-07-16

### Other

- update Cargo.lock dependencies

## [0.1.8](https://github.com/moq-dev/moq/compare/hang-cli-v0.1.7...hang-cli-v0.1.8) - 2025-06-29

### Other

- update Cargo.lock dependencies

## [0.1.7](https://github.com/moq-dev/moq/compare/hang-cli-v0.1.6...hang-cli-v0.1.7) - 2025-06-25

### Other

- update Cargo.lock dependencies

## [0.1.6](https://github.com/moq-dev/moq/compare/hang-cli-v0.1.5...hang-cli-v0.1.6) - 2025-06-20

### Other

- update Cargo.lock dependencies

## [0.1.2](https://github.com/moq-dev/moq/compare/hang-cli-v0.1.1...hang-cli-v0.1.2) - 2025-06-16

### Other

- update Cargo.lock dependencies

## [0.1.1](https://github.com/moq-dev/moq/compare/hang-cli-v0.1.0...hang-cli-v0.1.1) - 2025-06-03

### Other

- Add support for authentication tokens ([#399](https://github.com/moq-dev/moq/pull/399))
- Add location tracks, fix some bugs, switch to nix ([#401](https://github.com/moq-dev/moq/pull/401))
- Revamp origin/announced ([#390](https://github.com/moq-dev/moq/pull/390))
- Move config to a separate field to match the specification. ([#387](https://github.com/moq-dev/moq/pull/387))

## [0.1.0](https://github.com/moq-dev/moq/releases/tag/hang-cli-v0.1.0) - 2025-05-21

### Other

- Split into Rust/Javascript halves and rebrand as moq-lite/hang ([#376](https://github.com/moq-dev/moq/pull/376))
