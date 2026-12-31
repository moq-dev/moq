# [M] Fix TS Opus overflow, moq-archive split-group DVR/resume & OOM, WebRTC B-frames, FLV wrap, and hang parity

## Goal

Fix the verified container, archive, gateway, and Rust/JS `hang` parity bugs ahead of `0.23.0`:

1. **MPEG-TS Opus `u64` overflow & permanent catalog jitter poisoning (`rs/moq-mux/src/container/ts/import.rs:4255-4271`):** Use saturating/checked `u128` arithmetic for `samples * 1_000_000_000 / 48_000` and cap the declared Opus burst jitter (matching `burst()`'s `MAX_SPAN = 1s` cap at `ts/import.rs:3466`) so a 16 MiB `private_stream_1` Opus PES can neither overflow/panic nor permanently poison catalog `jitter`.
2. **`moq-archive` DVR & crash-resume split newest-group corruption (`rs/moq-archive/src/producer/track.rs:843-879`, `resume.rs:258-274`):** Keep the head object (`frame_start == 0`) and all continuations of the newest split group protected in `self.newest` during `Track::close()` (do not drain `self.newest` into `self.superseded` when flushing a continuation of the same `superseded_last` group) and on `resume::load_track` (retain all fragments of the newest group, matching consumer `Index::protected()` at `consumer/index.rs:171-180`).
3. **`moq-archive` consumer unbounded `open_indexed` memory growth (`rs/moq-archive/src/consumer/object.rs:217-237`):** Bound `held` / `got.meta.size` in `open_indexed` (aligned with producer `CEILING = 32 MiB`) so a corrupted or adversarial archive object cannot trigger exponential range fetches until OOM.
4. **WebRTC WHIP B-frame PTS clobbering & outbound HTTP bounds (`rs/moq-webrtc/src/session.rs:802-824`, `client/mod.rs:152-175, 212-222, 291-298`):**
   - Preserve B-frame presentation timestamps within a GOP after `ntp_epoch_us` activates in `IngestClock::normalize` instead of clamping every frame to `previous + 1` (keep keyframe/group monotonicity without destroying intra-GOP B-frame order).
   - Add an HTTP request timeout (`kio::clock::timeout` / client timeout) and a response-body byte cap on WHIP/WHEP `Client::exchange` / `answer`, and parse `a=candidate:` fields with `split_whitespace()` instead of `split(' ')`.
5. **32-bit FLV/RTMP timestamp wraparound & `TagReader` bounds (`rs/moq-mux/src/container/flv/{import,export}.rs`, `rs/moq-rtmp/src/flv.rs:146-152`):**
   - Unwrap 32-bit millisecond timestamps across `2^32 ms` (~49.71 days) in `flv::Import` (including B-frame `cts > 0` near wrap) so long-running RTMP streams never abort with `TimestampRewind`.
   - Rebase/wrap `flv::Export` `frame_timestamp_ms` cleanly for 24/7 broadcasts past day 49 (even for late joiners) instead of failing with `Error::TimestampRange`.
   - Validate `data_offset >= FILE_HEADER_LEN` and use checked arithmetic for `data_offset + 4` in `rs/moq-rtmp/src/flv.rs:146-152`.
6. **Rust/JS `hang` container parity (`js/hang/src/container/{loc,cts,legacy}.ts`):**
   - Enforce `Number.MAX_SAFE_INTEGER` guards in `loc.ts:62` (`micros`) and `cts.ts:37` (`Cts.decode`, matching Rust `checked_add`).
   - Allow `at >= this.#group.start` in `legacy.ts:414` (`Producer.#close`, matching `rs/moq-mux/src/container/producer.rs:64`) so zero-duration/coarse-timescale declared group ends are not silently dropped.
   - Reject `framerate <= 0` in `rs/moq-msf` and `js/msf`, and guard `rs/moq-msf` `serde_json` deserialization bounds cleanly (matching `FromStr`).

Non-goals: migrating `fmp4`/`flv`/`rtsp` to `kodecs-*` (tracked in [kodecs-mp4.md](/quest/0.24/kodecs-mp4.md), [kodecs-flv.md](/quest/0.24/kodecs-flv.md), [kodecs-rtsp.md](/quest/0.24/kodecs-rtsp.md)); graduating `moq-msf` to Rattle (tracked in [rattle-moq-msf.md](/quest/0.23.x/rattle-moq-msf.md)); `js/msf` `maxGroupDuration` ceil (already tracked in [cross-language-parity-fixes.md](/quest/0.22.0/cross-language-parity-fixes.md)).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ fix these verified media container, archive, gateway, and `hang` parity bugs in `0.22.0` ahead of `0.23.0`.

### Steps

1. **`rs/moq-mux` (TS Opus + FLV wrap) & `rs/moq-rtmp`:**
   - Fix `OpusStream::declare` (`ts/import.rs:4255-4271`) with checked/u128 math + `MAX_SPAN` cap, and add a regression test with a hostile multi-megabyte Opus PES.
   - Add 32-bit ms unwrap to `flv::Import` and rebase/wrap to `flv::Export`, fix `TagReader::next` `data_offset` validation in `rs/moq-rtmp/src/flv.rs`, and add wraparound unit tests crossing `0xFFFF_FFFF -> 0x0000_0000` (and late-join past day 49).
2. **`rs/moq-archive`:**
   - Fix `producer/track.rs:856-864` (`Track::close`) and `producer/resume.rs:258-274` (`load_track`) so all fragments of a split newest group stay protected in `self.newest` (matching `consumer/index.rs:171-180`).
   - Cap `open_indexed` reads in `consumer/object.rs:217-237` to `CEILING`.
   - Add tests for multi-object split newest group + DVR expiry + crash/resume + consumer `Live` read, and oversized corrupted object rejection.
3. **`rs/moq-webrtc`:**
   - Fix `IngestClock::normalize` (`session.rs:802-824`) so B-frame PTS ordering within a GOP is preserved after `ntp_epoch_us` activates, while keeping keyframe/group start monotonic; add an A/V RTCP SR + B-frame GOP regression test.
   - Add timeout + max-body cap to WHIP/WHEP HTTP client (`client/mod.rs`) and `split_whitespace()` candidate parsing; add unit tests.
4. **`js/hang`, `rs/moq-msf`, `js/msf`:**
   - Add `MAX_SAFE_INTEGER` checks in `js/hang/src/container/{loc,cts}.ts`, fix `at >= this.#group.start` in `legacy.ts:414`, reject `framerate <= 0` in `moq-msf`/`js/msf`, and add unit tests.
5. **Verify:** Run `just rs fast moq-mux`, `just rs fast moq-archive`, `just rs fast moq-webrtc`, `just rs fast moq-rtmp`, `just rs fast moq-msf`, `just js fast hang`, `just js fast msf`, and `just check`.

Public API: none. Wire: none.

## Related

- [Migrate moq-mux FLV container to kodecs-flv](/quest/0.24/kodecs-flv.md) - carry 32-bit wraparound invariants into `kodecs-flv`
- [Port moq-msf to a single-source Rattle crate](/quest/0.23.x/rattle-moq-msf.md) - carry MSF validation parity into Rattle
