# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.12](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.11...moq-hls-v0.22.12) - 2026-12-26

### Added

- *(hls)* play a recording, or any range of it, as VOD ([#13609](https://github.com/moq-dev/moq/pull/13609))
- *(archive)* serve metadata and ranged history without downloading media ([#13563](https://github.com/moq-dev/moq/pull/13563))
- *(hang,msf)* limit a catalog to 1 MiB and 256 renditions ([#13228](https://github.com/moq-dev/moq/pull/13228))
- *(mux)* size the default export delay from the source and fail empty tracks ([#13364](https://github.com/moq-dev/moq/pull/13364))
- *(hls,webrtc,cli)* resolve cross-broadcast catalog references in HLS and WHEP export ([#13298](https://github.com/moq-dev/moq/pull/13298))
- *(hls)* serve LL-HLS playlist delta updates ([#13149](https://github.com/moq-dev/moq/pull/13149))

### Fixed

- *(moq-hls)* limit what includes and playlists list ([#14259](https://github.com/moq-dev/moq/pull/14259))
- *(hls)* keep DASH timelines from wrapping past u64 milliseconds ([#14191](https://github.com/moq-dev/moq/pull/14191))
- *(hls)* line up recorded variants and list long GOPs without gaps ([#14015](https://github.com/moq-dev/moq/pull/14015))
- *(hls)* start live windows at the last in-place config change ([#13977](https://github.com/moq-dev/moq/pull/13977))
- *(hls)* keep a segment removed from a live playlist servable for a grace period ([#13926](https://github.com/moq-dev/moq/pull/13926))
- *(hls)* keep a predecessor's LL-HLS parts across rendition replacements ([#13905](https://github.com/moq-dev/moq/pull/13905))
- *(hls)* keep LL-HLS parts consistent as a track changes ([#13780](https://github.com/moq-dev/moq/pull/13780))
- *(hls)* list a replaced track's last segment before EXT-X-ENDLIST ([#13779](https://github.com/moq-dev/moq/pull/13779))
- *(hls)* serve Low-Latency HLS only when opted in ([#13757](https://github.com/moq-dev/moq/pull/13757))
- *(hls)* percent-encode what XML cannot carry in a DASH id ([#13735](https://github.com/moq-dev/moq/pull/13735))
- *(hls)* list a recording's whole --window, not its last 30 seconds ([#13661](https://github.com/moq-dev/moq/pull/13661))
- *(mux,watch)* start live joins on a whole group that has time to arrive ([#13477](https://github.com/moq-dev/moq/pull/13477))
- *(net)* judge a resumed track's live floor by the budget a reader asked for ([#13485](https://github.com/moq-dev/moq/pull/13485))
- *(hls)* stop pausing the clock over real sockets in the reload test ([#13427](https://github.com/moq-dev/moq/pull/13427))
- *(moq-cli)* serve exactly the named broadcast from every gateway ([#13419](https://github.com/moq-dev/moq/pull/13419))
- *(hls)* read an open LL-HLS segment through one subscription ([#13410](https://github.com/moq-dev/moq/pull/13410))
- *(hls)* expire lone groups from their GROUP_END and keep the DASH delay in its window ([#13398](https://github.com/moq-dev/moq/pull/13398))
- *(hls)* bound live playlist windows by each track's max age ([#13365](https://github.com/moq-dev/moq/pull/13365))
- *(hls)* release retired renditions that list nothing ([#13352](https://github.com/moq-dev/moq/pull/13352))
- *(hls)* list the last segment's parts in the final playlist, and play hls.js at low latency nightly ([#13148](https://github.com/moq-dev/moq/pull/13148))
- *(hls)* keep rendition drops off the feed lock ([#13337](https://github.com/moq-dev/moq/pull/13337))
- *(hls)* parse playlists under a path ending in seg ([#13335](https://github.com/moq-dev/moq/pull/13335))
- *(hls)* pin a broadcast's segment interval ([#13312](https://github.com/moq-dev/moq/pull/13312))
- *(hls)* read import playlists from their held text ([#13250](https://github.com/moq-dev/moq/pull/13250))
- *(hls)* stop asking upstream about sparse keys on moq-lite-05/06 copies ([#13207](https://github.com/moq-dev/moq/pull/13207))
- *(cli)* keep imported media cached for its --max-age ([#13166](https://github.com/moq-dev/moq/pull/13166))
- *(hls)* release a replaced rendition outside its successor's claim ([#13157](https://github.com/moq-dev/moq/pull/13157))
- *(webrtc,hls)* keep FFmpeg WHIP in sync, and test broadcast transcodes end to end ([#13123](https://github.com/moq-dev/moq/pull/13123))
- *(hls)* list segments from sparse group keys over moq-lite-05/06 ([#13130](https://github.com/moq-dev/moq/pull/13130))
- *(mux,hls)* time the last frame by its neighbors and name TS as unsupported ([#13039](https://github.com/moq-dev/moq/pull/13039))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- *(js)* cut the cost of five slow net and watch tests ([#14233](https://github.com/moq-dev/moq/pull/14233))
- *(moq-hls)* narrow the unreadable-object range sweep to its boundaries ([#14244](https://github.com/moq-dev/moq/pull/14244))
- *(kuic,relay,hls)* split the connection, cluster, and export monoliths ([#14164](https://github.com/moq-dev/moq/pull/14164))
- consolidate the hls, kixel-net, cli, archive and stats tests ([#13951](https://github.com/moq-dev/moq/pull/13951))
- *(hls)* pause the clock in the catalogless broadcaster tests ([#14031](https://github.com/moq-dev/moq/pull/14031))
- *(moq-archive)* download the newest archived group only once it is read ([#13962](https://github.com/moq-dev/moq/pull/13962))
- Avoid starting root live watchers for cold HLS Server range and recorded requests ([#13998](https://github.com/moq-dev/moq/pull/13998))
- *(hls)* split export/rendition.rs into domain submodules ([#13944](https://github.com/moq-dev/moq/pull/13944))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- *(quest)* drain legacy m3 to m5 into versioned milestones ([#13481](https://github.com/moq-dev/moq/pull/13481))
- *(hls,mux,cli)* keep per-rendition work linear in a catalog ([#13326](https://github.com/moq-dev/moq/pull/13326))
- Sweep fan-out benchmarks over publishers and viewers and add HLS fan-out ([#12879](https://github.com/moq-dev/moq/pull/12879))
- Serve LL-HLS playlists with blocking reload ([#12733](https://github.com/moq-dev/moq/pull/12733))
- Static Hang catalogs and eager hinted sync.interval in moq-mux and @moq/publish ([#12313](https://github.com/moq-dev/moq/pull/12313))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- *(moq-hls)* fuzz HLS export, and check moq-mux exporter timestamp ticks ([#12720](https://github.com/moq-dev/moq/pull/12720))
- *(hls)* verify open LL-HLS parts across joins, listing and resize ([#12722](https://github.com/moq-dev/moq/pull/12722))
- *(rs)* gate explicit panics in six untrusted-input crates ([#12703](https://github.com/moq-dev/moq/pull/12703))
- Never serve different bytes under one HLS segment URL across edges ([#12598](https://github.com/moq-dev/moq/pull/12598))
- Cooperatively stop moq import on Ctrl-C/SIGTERM and finish active tracks ([#12496](https://github.com/moq-dev/moq/pull/12496))
- Migrate workspace model-checker dependency from kla to klaw 0.6.0 ([#12674](https://github.com/moq-dev/moq/pull/12674))

### Added

- `export::Rendition::vod(start..end)` returns the playlist of a whole recording or any range of it (`export::vod::Playlist`), reading only that rendition's frame headers over that range. `Server` answers `media.m3u8?start=&end=` with it, in decimal seconds of media time, and a master carries both to its media playlists. A finished recording lists as a VOD playlist whose target duration is its longest segment's, an object its store can't read lists as gaps, and each config the catalog declared maps its own init. `Broadcaster::vod_start(range)` finds where the renditions of a complete range start together, for `export::vod::Playlist::with_align`, which lists gaps up to a rendition that starts late and nothing for the segments a long GOP runs over; a master served for the range does so. `Error::RangeTooLong` and `Error::UntimedTrack` (`Error::is_range_refused`) are the ranges no playlist serves.
- `server::Config::low_latency` serves live media playlists as Low-Latency HLS: parts, blocking reloads, delta updates and rendition reports. It is off by default, so playlists stay classic HLS and ignore `_HLS_*` directives. Turning it on fetches recent segments to index their parts, and a cache in front must key playlists by the full query.

### Changed

- Rendering a master playlist, following rendition changes, and waiting on `include`s cost less for a catalog with many renditions or includes. The playlists are unchanged.
- A segment that slid out of the live playlist is still served under its URL while the source keeps its media.

### Fixed

- A playlist of a recording made before the export joined lists the whole configured window, instead of its last 30 seconds.
- A playlist whose rendition is removed soon after its track was replaced lists the replaced track's last segment before `EXT-X-ENDLIST`, instead of ending without it.
- A finished recording whose publisher emptied the catalog before ending serves the renditions the catalog last listed, in live playlists too, instead of none.

## [0.22.11](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.10...moq-hls-v0.22.11) - 2026-12-26

### Fixed

- *(moq-hls)* limit catalogs, and what includes and playlists list

## [0.22.10](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.9...moq-hls-v0.22.10) - 2026-12-25

### Fixed

- *(hls)* percent-encode what XML cannot carry in a DASH id

## [0.22.9](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.8...moq-hls-v0.22.9) - 2026-12-24

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.22.8](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.7...moq-hls-v0.22.8) - 2026-12-24

### Fixed

- *(hls)* read the playlist window before a rendition's watcher lock (backport #12733)

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.6...moq-hls-v0.22.7) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.5...moq-hls-v0.22.6) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.4...moq-hls-v0.22.5) - 2026-12-20

### Added

- Export byte-range parts while a segment is still open.
- Export MSF catalogs using the broadcast name and `maxGroupDuration`. An optional fallback interval supports catalogs missing `sync.interval`.

### Fixed

- Wait for included catalogs and audio before serving the first master playlist. Preserve recording media across long pauses.

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.3...moq-hls-v0.22.4) - 2026-12-13

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.2...moq-hls-v0.22.3) - 2026-12-11

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.1...moq-hls-v0.22.2) - 2026-12-08

### Other

- updated the following local packages: moq-net, hang, kio, moq-mux

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-hls-v0.22.0...moq-hls-v0.22.1) - 2026-12-07

### Other

- updated the following local packages: moq-mux

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.25...moq-hls-v0.22.0) - 2026-12-06

### Fixed

- The first master playlist request on a cold on-demand path serves the job the claim started instead of failing on the claim's broadcast. A `named` server refuses the job's minted identity without asking it for its catalog.

## [0.5.25](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.24...moq-hls-v0.5.25) - 2026-11-23

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.24](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.23...moq-hls-v0.5.24) - 2026-11-11

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.23](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.22...moq-hls-v0.5.23) - 2026-11-08

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.22](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.21...moq-hls-v0.5.22) - 2026-11-05

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.21](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.20...moq-hls-v0.5.21) - 2026-11-03

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.20](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.19...moq-hls-v0.5.20) - 2026-11-03

### Other

- updated the following local packages: kio, moq-net, moq-mux, hang

## [0.5.19](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.18...moq-hls-v0.5.19) - 2026-10-30

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.5.18](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.17...moq-hls-v0.5.18) - 2026-10-28

### Fixed

- *(hls)* hold import resources and redirects to the playlist origin (backport #6374)

## [0.5.17](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.16...moq-hls-v0.5.17) - 2026-10-22

### Other

- updated the following local packages: kio, moq-net, moq-mux, hang

## [0.5.16](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.15...moq-hls-v0.5.16) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.15](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.14...moq-hls-v0.5.15) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.14](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.13...moq-hls-v0.5.14) - 2026-10-14

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.13](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.12...moq-hls-v0.5.13) - 2026-10-13

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.12](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.11...moq-hls-v0.5.12) - 2026-10-11

### Fixed

- *(hls)* a recorder cursor records a publisher without FETCH (backport #5209)
- *(hls)* retain init decoded from completed segments ([#4840](https://github.com/moq-dev/moq/pull/4840))

## [0.5.11](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.10...moq-hls-v0.5.11) - 2026-10-05

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.10](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.9...moq-hls-v0.5.10) - 2026-10-03

### Fixed

- *(hls)* an estimated framerate keeps the rendition ([#4641](https://github.com/moq-dev/moq/pull/4641))

## [0.5.9](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.8...moq-hls-v0.5.9) - 2026-09-30

### Fixed

- *(hls,auth)* redact credentials from URLs in errors ([#4536](https://github.com/moq-dev/moq/pull/4536))

## [0.5.8](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.7...moq-hls-v0.5.8) - 2026-09-27

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.7](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.6...moq-hls-v0.5.7) - 2026-09-26

### Added

- end a broadcast with close() in every language ([#4031](https://github.com/moq-dev/moq/pull/4031))
- *(moq-mux)* catalog delay measures cross-rendition encoder lateness ([#4170](https://github.com/moq-dev/moq/pull/4170))

## [0.5.6](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.5...moq-hls-v0.5.6) - 2026-09-26

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.5](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.4...moq-hls-v0.5.5) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.5.4](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.3...moq-hls-v0.5.4) - 2026-09-25

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.3](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.2...moq-hls-v0.5.3) - 2026-09-25

### Added

- *(gateway)* expose the loop and handler the gateway binaries run ([#3964](https://github.com/moq-dev/moq/pull/3964))
- *(moq-hls)* version init URLs by content hash and segment URLs by generation ([#4053](https://github.com/moq-dev/moq/pull/4053))

### Fixed

- *(moq-hls)* stamp discontinuities once in the timeline fanout ([#4075](https://github.com/moq-dev/moq/pull/4075))
- *(net)* a broadcast exists only while announced ([#4021](https://github.com/moq-dev/moq/pull/4021))
- *(moq-hls)* align cursor discontinuities across renditions ([#4065](https://github.com/moq-dev/moq/pull/4065))

## [0.5.2](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.1...moq-hls-v0.5.2) - 2026-09-24

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.5.1](https://github.com/moq-dev/moq/compare/moq-hls-v0.5.0...moq-hls-v0.5.1) - 2026-09-23

### Other

- updated the following local packages: moq-tokio, hang, moq-mux

## [0.5.0](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.16...moq-hls-v0.5.0) - 2026-09-23

### Added

- *(gateway)* [**breaking**] align embedding APIs ([#3818](https://github.com/moq-dev/moq/pull/3818))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(hang)* [**breaking**] unify catalog APIs ([#3813](https://github.com/moq-dev/moq/pull/3813))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(net)* [**breaking**] announce prefixes on every wire; consumers read paths ([#3770](https://github.com/moq-dev/moq/pull/3770))
- *(net)* [**breaking**] one name per announce, request, and origin config concept ([#3725](https://github.com/moq-dev/moq/pull/3725))
- *(hang)* [**breaking**] one continuous broadcast clock at the catalog root ([#3675](https://github.com/moq-dev/moq/pull/3675))

### Fixed

- *(hls)* advertise only playable renditions ([#3824](https://github.com/moq-dev/moq/pull/3824))

### Other

- Unify mux track and rendition ownership ([#3857](https://github.com/moq-dev/moq/pull/3857))
- *(net)* [**breaking**] name path roles without new types ([#3826](https://github.com/moq-dev/moq/pull/3826))
- *(net)* [**breaking**] return the next deadline from driver polls ([#3828](https://github.com/moq-dev/moq/pull/3828))
- *(net)* [**breaking**] drive time and cache cleanup explicitly ([#3825](https://github.com/moq-dev/moq/pull/3825))
- *(net)* expose route cost fields ([#3802](https://github.com/moq-dev/moq/pull/3802))
- Merge origin/main into dev
- Merge remote-tracking branch 'origin/main' into merge-main-into-dev-20260914

### Changed

- [**breaking**] Read the broadcast timeline from `catalog.archive`
  instead of the removed root `timeline` entry.

### Fixed

- Answer 404 for a segment the relay cannot serve because the group is not cached or the publisher is gone, and 500 only for a genuine failure. Classification uses the named moq-lite stream codes (local variants and received `Error::Stream` codes), so a miss that crossed a session no longer   looks like an internal error. IETF stream-reset misses still answer 500.

## [0.4.16](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.15...moq-hls-v0.4.16) - 2026-09-17

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.4.15](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.14...moq-hls-v0.4.15) - 2026-09-13

### Other

- updated the following local packages: kio, moq-net, hang, moq-mux

## [0.4.14](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.13...moq-hls-v0.4.14) - 2026-09-09

### Other

- updated the following local packages: kio, moq-net, moq-mux, hang

## [0.4.13](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.12...moq-hls-v0.4.13) - 2026-09-02

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.4.12](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.11...moq-hls-v0.4.12) - 2026-09-01

### Other

- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.4.11](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.10...moq-hls-v0.4.11) - 2026-08-26

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.4.10](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.9...moq-hls-v0.4.10) - 2026-08-24

### Other

- updated the following local packages: kio

## [0.4.9](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.8...moq-hls-v0.4.9) - 2026-08-20

### Other

- updated the following local packages: moq-mux

## [0.4.8](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.7...moq-hls-v0.4.8) - 2026-08-14

### Fixed

- *(mux)* derive missing video geometry ([#2840](https://github.com/moq-dev/moq/pull/2840))
- *(path)* resolve catalog references like URLs ([#2855](https://github.com/moq-dev/moq/pull/2855))

## [0.4.7](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.6...moq-hls-v0.4.7) - 2026-08-13

### Fixed

- *(moq-hls)* bind renditions to the broadcast their catalog came from ([#2795](https://github.com/moq-dev/moq/pull/2795))

## [0.4.6](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.5...moq-hls-v0.4.6) - 2026-08-06

### Added

- *(hang)* declare a configurable 30s retention on media tracks, and fix relayed cache misses ([#2615](https://github.com/moq-dev/moq/pull/2615))
- fail-fast retries: jittered backoff bounded by time, not error type ([#2647](https://github.com/moq-dev/moq/pull/2647))

## [0.4.5](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.4...moq-hls-v0.4.5) - 2026-08-05

### Other

- *(rs)* clean up pedantic clippy warnings ([#2621](https://github.com/moq-dev/moq/pull/2621))

## [0.4.4](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.3...moq-hls-v0.4.4) - 2026-08-03

### Fixed

- *(moq-hls)* support nested and encoded HLS routes ([#2598](https://github.com/moq-dev/moq/pull/2598))

## [0.4.3](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.2...moq-hls-v0.4.3) - 2026-07-27

### Other

- updated the following local packages: kio

## [0.4.2](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.1...moq-hls-v0.4.2) - 2026-07-25

### Other

- updated the following local packages: moq-mux

## [0.4.1](https://github.com/moq-dev/moq/compare/moq-hls-v0.4.0...moq-hls-v0.4.1) - 2026-07-24

### Other

- updated the following local packages: moq-mux

## [0.4.0](https://github.com/moq-dev/moq/compare/moq-hls-v0.3.0...moq-hls-v0.4.0) - 2026-07-22

### Added

- *(moq-hls)* [**breaking**] expose a credential-aware serve surface for embedders ([#2438](https://github.com/moq-dev/moq/pull/2438))
- *(moq-hls)* Producer/Consumer cursors for recording a broadcast ([#2389](https://github.com/moq-dev/moq/pull/2389))

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))
- *(moq-hls)* release retired renditions instead of force-closing them ([#2394](https://github.com/moq-dev/moq/pull/2394))

### Other

- [**breaking**] pre-bump API polish across the release batch ([#2423](https://github.com/moq-dev/moq/pull/2423))
- *(mux)* [**breaking**] unseal catalog renditions and make timelines explicit/shareable ([#2420](https://github.com/moq-dev/moq/pull/2420))
- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
- Merge main into dev
- *(moq-hls)* [**breaking**] replace the Authorizer callback with router middleware ([#2340](https://github.com/moq-dev/moq/pull/2340))
- Merge branch 'main' into dev
- Merge branch 'main' into dev

## [0.3.0](https://github.com/moq-dev/moq/compare/moq-hls-v0.2.0...moq-hls-v0.3.0) - 2026-07-16

### Fixed

- *(moq-hls)* release track subscriptions when an export pauses ([#2298](https://github.com/moq-dev/moq/pull/2298))

### Other

- *(moq-hls)* reshape import around per-track ownership, fix HLS conformance ([#2299](https://github.com/moq-dev/moq/pull/2299))

## [0.2.0](https://github.com/moq-dev/moq/compare/moq-hls-v0.1.0...moq-hls-v0.2.0) - 2026-07-15

### Fixed

- *(moq-hls)* reconcile catalog renditions ([#2266](https://github.com/moq-dev/moq/pull/2266))
- *(moq-hls)* account for audio groups in master variants ([#2264](https://github.com/moq-dev/moq/pull/2264))
- *(moq-hls)* release source subscriptions when a Broadcaster is dropped ([#2254](https://github.com/moq-dev/moq/pull/2254))

### Other

- rewrite export::Broadcaster as an owned poll-driven state machine ([#2258](https://github.com/moq-dev/moq/pull/2258))

## [0.0.1](https://github.com/moq-dev/moq/releases/tag/moq-hls-v0.0.1) - 2026-06-30

### Other

- preserve discontinuity sequence through fMP4 import ([#1945](https://github.com/moq-dev/moq/pull/1945))
- unify rendition selection behind select::Broadcast
- [codex] Route HLS CLI import through moq-hls ([#1939](https://github.com/moq-dev/moq/pull/1939))
- [codex] Backport moq-hls to main ([#1924](https://github.com/moq-dev/moq/pull/1924))
