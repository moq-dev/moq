# [M] Align Rust and JavaScript MSF catalog parsing and pin with a shared fixture

## Goal

Rust (`moq-msf` with `moq-mux`'s `from_msf`) and JavaScript (`@moq/msf` with `@moq/watch`'s `toHang`) accept the same MSF catalogs with the same meaning, refusing the whole catalog on any malformed or unusable track (matching hang [moq-dev/moq#7035](https://github.com/moq-dev/moq/pull/7035) and current Rust), pinned by one shared realistic fixture.

Non-goals: breaking public API changes (`toHang` stays synchronous and `@moq/msf` schema types stay unchanged under `phase = "additive"`), writing a custom JS JSON lexer to distinguish `1.0` from `1`, bloating the fixture with exhaustive IETF edge cases (MSF is a low-effort compatibility layer per `AGENTS.md`), or changing hang catalog rules.

## Plan

Decided (triage of [#13513](https://github.com/moq-dev/moq/issues/13513)): ✅ align JS (`js/watch/src/msf.ts`, `js/msf/src/catalog.ts`) with Rust (`rs/moq-mux/src/catalog/msf/consumer.rs`, `rs/moq-msf/src/lib.rs`) so malformed or unusable tracks refuse the whole catalog with no silent dropping or 48 kHz / 2 ch fallback defaults, honor `maxGroupDuration` as `sync.interval`, read CMAF init data synchronously inside `toHang`, and pin both sides with one shared realistic compatibility-layer fixture (rejected: relaxing Rust to drop malformed tracks silently; keeping JS audio fallback defaults or lazy-skipped CMAF init checks; making `toHang` async, which breaks `@moq/watch`'s `0.22.x` public API; building an exhaustive IETF fuzz-matrix fixture).

### 1. Wire-layer schema bounds and `null` refusal (`rs/moq-msf/src/lib.rs`, `js/msf/src/catalog.ts`)

- **Integer types and safe-integer bounds (`js/msf/src/catalog.ts`)**:
  - Add `.check(z.int(), z.nonnegative(), z.lte(...))` to track integer fields currently declared as plain `z.optional(z.number())`:
    - `width`, `height`, `samplerate`, `renderGroup`, `altGroup`: `0..=0xffff_ffff` (`u32`, matching Rust `Option<u32>`).
    - `maxGrpSapStartingType`, `maxObjSapStartingType`: `0..=0xff` (`u8`, matching Rust `Option<u8>`).
    - `bitrate`: `0..=Number.MAX_SAFE_INTEGER` (`u53`).
  - Add `z.lte(Number.MAX_SAFE_INTEGER)` alongside `z.nonnegative()` on `jitter` and `delay` (matching `maxGroupDuration`).
  - Keep every schema field typed as `ZodMiniOptional<ZodMiniNumber<number>>` so `js/msf/api/index.api.md` does not change under `phase = "additive"`. Non-integer fractions (`1.5`) are refused on every track at `Msf.decode` time; `1.0` remains indistinguishable from `1` after `JSON.parse` (matching `rs/hang/fixtures/catalog-parity.json`).
- **Rust wire bounds (`rs/moq-msf/src/lib.rs`)**:
  - Bound `generated_at`, `bitrate`, and `mpeg2ts_mux_rate` to `0..=MAX_SAFE_INTEGER` (`(1 << 53) - 1`) on both deserialize and serialize (matching `max_group_duration`, `js/msf`, and hang [moq-dev/moq#7035](https://github.com/moq-dev/moq/pull/7035)).
  - Bound `jitter` and `delay` to `0.0..=MAX_SAFE_INTEGER as f64` ms (matching `max_group_duration` and `js/msf`).
  - Validate `mpeg2ts_pcr_pid` in `1..=0x1ffe` (`1..=8190`), matching `js/msf/src/catalog.ts:39` (PID 0 is PAT; 8191 is null packet).
- **Refuse `null` in optional fields (`rs/moq-msf/src/lib.rs`, `rs/moq-msf/src/test.rs`, `rs/moq-mux/src/catalog/msf/consumer.rs`)**:
  - Mirror hang [moq-dev/moq#8978](https://github.com/moq-dev/moq/pull/8978) (`rs/hang/src/catalog/mod.rs:117` `NotNull<T>`): add a private `NotNull<T>` `serde_with` adapter paired with `#[serde(default)]` on every optional root and track field in `rs/moq-msf/src/lib.rs` (leaving unknown extension members in `ext` free to carry `null`). This matches `js/msf/src/catalog.ts` (`z.optional(...)` already refuses `null`, including `js/msf/src/catalog.test.ts:269`) without breaking `js/msf/api/index.api.md`.
  - Update the `Track::max_group_duration` doc comment (`rs/moq-msf/src/lib.rs:245`), `max_group_duration_bounds` (`rs/moq-msf/src/test.rs:576-579`), and `a_null_max_group_duration_is_absent` (`rs/moq-mux/src/catalog/msf/consumer.rs:898-916`) to assert `null` is refused.

### 2. JS MSF-to-hang conversion parity (`js/watch/src/msf.ts`, `js/watch/src/base64.ts`, `js/hang/src/cmaf/decode.ts`)

- **Whole-catalog refusal on malformed tracks (`js/watch/src/msf.ts`)**:
  - Keep unsupported non-media packaging skipped on video/audio (`mediatimeline`, `eventtimeline`, unknown packaging) before checking `codec` or `initData`, matching Rust `container_from_msf` (`rs/moq-mux/src/catalog/msf/consumer.rs:244-261`).
  - For text tracks (`caption`, `subtitle`, or a custom role other than `audiodescription`/`signlanguage` with a text codec), retain unsupported packaging as `{ kind: "unknown", raw: { kind: track.packaging } }` with `format: track.codec ?? track.packaging`, matching Rust `text_config_from_msf` (`rs/moq-mux/src/catalog/msf/consumer.rs:303-339`) and `unsupported_text_packaging_is_kept_as_an_unknown_container` / `a_codecless_eventtimeline_caption_is_listed`.
  - Keep the player's text UI and renderer from picking or delaying on unrenderable containers (`js/watch/src/text/source.ts:16-18`, `js/watch/src/ui/components/captions-button.ts:16-33`, `js/watch/src/ui/components/captions.ts:47-70`): update `renderable(config)` to require a text-renderable container (`legacy`, `loc`, `raw`, or `cts`, matching `js/watch/src/text/renderer.ts:298-310`, rejecting `unknown` and `cmaf` so an `eventtimeline` track with `delay` never holds the playback clock), and filter `captionsButton` and `captionsTab` to `renderable(config)` entries while keeping `text.out.available` as the full catalog text map.
  - Check `track.role !== undefined` (not truthy `track.role`) when matching custom roles with text codecs, so `role: ""` with `codec: "vtt"` maps to text as in Rust `from_msf` (`rs/moq-mux/src/catalog/msf/consumer.rs:195-205`).
  - Check `track.codec === undefined` (not `!track.codec`) across video, audio, and supported-packaging text, throwing when missing. Empty string `codec: ""` stays an unknown codec/format (matching Rust and `rs/hang/fixtures/catalog-parity.json`), so video with `codec: ""` and `height: 0` is no longer skipped and refuses the catalog.
  - Validate video and audio codec strings against `@moq/hang/catalog`'s codec grammar (`VideoConfigSchema.shape.codec` / `AudioConfigSchema.shape.codec`, reusing the parity-tested `avc1`/`avc3`, `hvc1`/`hev1`, `vp09`, `av01`, `mp4a.40.*` rules) so malformed structured codecs like `avc1.zz` refuse the catalog while unknown strings like `future` or `""` stay accepted. Also run `Catalog.checkRenditions(root)` at the end of `toHang` (matching Rust `Consumer::poll_next` at `rs/moq-mux/src/catalog/msf/consumer.rs:77`) while preserving `jitter: 0` as `u53(0)` (`js/watch/src/msf.test.ts:174`).
- **Strict padded base64 `initData` (`js/watch/src/msf.ts`, `js/watch/src/base64.ts`)**:
  - Check `track.initData !== undefined` (not truthy `track.initData`) so `initData: ""` decodes to empty bytes (`description: ""` on non-CMAF video/audio; `Container::Cmaf { init: "" }` on CMAF text or explicit-param CMAF audio, matching Rust `decode_init_data`).
  - Reject unpadded, whitespace-containing, or non-canonical base64 (matching Rust `base64::engine::general_purpose::STANDARD` and `z.base64()`) instead of relying on permissive `atob`, and remove the `try/catch` in `toContainer` (`js/watch/src/msf.ts:27-32`) so malformed base64 throws on CMAF tracks and on non-CMAF video/audio tracks. Do not decode `initData` on non-CMAF text tracks, matching Rust `text_config_from_msf`.
  - Throw when `packaging === "cmaf"` and `track.initData === undefined` (video, audio, or text), matching Rust `Error::MissingCmafInit` (`cmaf_without_init_data_is_error`).
- **Audio parameter derivation without fallback defaults (`js/watch/src/msf.ts`)**:
  - Delete `DEFAULT_SAMPLE_RATE` and `DEFAULT_NUMBER_OF_CHANNELS`.
  - Restrict numeric `channelConfig` parsing (`js/watch/src/msf.ts:129-132`) to `u32` (`<= 0xffff_ffff`, optional leading `+`, matching Rust `s.parse::<u32>().ok()`): `"0"` refuses as non-positive, while values over `u32::MAX` (such as `"4294967296"`) fall through to `initData` derivation (or refuse if `initData` cannot supply it).
  - Enforce `u32` upper bound (`<= 0xffff_ffff`) in `positive()` for `width`, `height`, `samplerate`, and `channelConfig`.
  - When `samplerate` or `channelConfig` is missing/non-u32 on non-CMAF audio (`loc`, `legacy`, `raw`, `cts`), derive from `initData` and throw if absent, unsupported, or malformed (matching `audio_missing_samplerate_and_channels_without_init_data_errors` and `derive_from_codec_config`):
    - AAC (`codec.startsWith("mp4a.40.")`, already validated by `AudioConfigSchema.shape.codec`): `Catalog.Aac.parseConfig(init)`. Match Rust's `AudioCodec::from_str` (`rs/hang/src/catalog/audio/codec.rs:123`), which treats every valid `mp4a.40.<N>` (including xHE-AAC `mp4a.40.42`) as AAC and treats `mp4a.67` as an unknown codec (so JS refuses `mp4a.67` without explicit `samplerate`/`channelConfig` just as Rust does, instead of gating on `Catalog.Aac.objectType(codec)`).
    - Opus (`codec === "opus"`): validate RFC 7845 `OpusHead` directly (19-byte minimum, `"OpusHead"` magic, version `<= 15`, family/channel-count/mapping-table validation per `rs/moq-mux/src/codec/opus/mod.rs:103-135` and `mapping.rs:70-115`, and zero trailing bytes; rate `48000`). Do not tighten `Catalog.Opus.channelCount`, which also handles stripped headers and `dOps` payloads for other callers.
    - FLAC (`codec === "flac"`): parse `"fLaC"` marker + block type 0 (`STREAMINFO`) 42-byte header for sample rate and channel count, matching `rs/moq-mux/src/codec/flac/mod.rs` (`flac_params_derived_from_streaminfo`).
- **Synchronous CMAF init inspection (`js/watch/src/msf.ts`, `js/hang/src/cmaf/decode.ts`)**:
  - Keep `toHang(msf: Msf.Catalog, base?: Path.Valid): Catalog.Root` synchronous (`js/watch/api/index.api.md:424`; downstream `moq.pro` calls it synchronously in `broadcastCatalog.svelte.ts`) by importing the pure-TS CMAF init parser from `@moq/hang/cmaf` synchronously (`@moq/hang/cmaf` has zero extra dependencies and is already externalized in `js/watch/vite.config.ts`).
  - Add an additive helper in `js/hang/src/cmaf/decode.ts` (reusing its existing `boxes`/`Reader`/`extractAudioSpecificConfig` without breaking `decodeInitSegment` or `InitSegment`, and updating `js/hang/api/cmaf.api.md`) to match Rust `cmaf_moov`, `cmaf_video_description`, and `derive_from_cmaf_moov` (`rs/moq-mux/src/catalog/msf/consumer.rs:511-603`):
    - **CMAF video**: require a valid `moov` box, walk every `trak` and `stsd` sample entry, match the declared video codec (`avc1.*` -> `avc1`/`avcC`, `avc3.*` -> `avc3`/`avcC`, `hvc1.*` -> `hvc1`/`hvcC`, `hev1.*` -> `hev1`/`hvcC`, `av01.*` -> `av01`/`av1C`, `vp09.*` -> `vp09`/`vpcC`, `vp8` -> `vp08` with `description: undefined`), throw if missing or mismatched, and set `VideoConfig.description` to the extracted hex bytes.
    - **CMAF audio** (when `samplerate` or `channelConfig` is missing/non-u32): require a valid `moov` box, walk every `trak` and `stsd` sample entry for `mp4a` (`esds` -> `Catalog.Aac.parseConfig`) or `Opus` (`dOps` -> `output_channel_count > 0` at `48000` Hz), and throw if malformed or no audio sample entry is found.
- **`maxGroupDuration` to `sync.interval` (`js/watch/src/msf.ts`)**:
  - Track each listed audio and video rendition's `maxGroupDuration` in a map keyed by track name, deleting the key whenever a later track with the same name replaces or drops it (mirroring `groups` in `rs/moq-mux/src/catalog/msf/consumer.rs:131-190`).
  - Mirror `join_interval` (`rs/moq-mux/src/catalog/msf/consumer.rs:224-232`): when there is at least one listed audio or video rendition and every one declares a positive `maxGroupDuration`, set `root.sync = { interval: u53(Math.ceil(longest)) }`; otherwise omit `root.sync`.
- **TSDoc**: update `toHang`'s doc comment (`js/watch/src/msf.ts:165-180`) to reflect whole-catalog refusal, CMAF init validation, unknown-container text retention, and `sync.interval`.

### 3. Rust `delay: 0` alignment (`rs/moq-mux/src/catalog/msf/consumer.rs`)

- Normalize `delay: 0` to `None` (`track.delay.filter(|d| !d.is_zero())`) in `text_config_from_msf`, `video_config_from_msf`, and `audio_config_from_msf` (`rs/moq-mux/src/catalog/msf/consumer.rs:337, 378, 428`), matching `js/watch/src/msf.ts` (`delayMillis(0) => undefined`) and `hang::catalog::MillisCeil` (`rs/hang/src/catalog/millis.rs:20-25`). Keep `jitter: 0` preserved as `Some(Duration::ZERO)` / `u53(0)` in both languages.

### 4. Shared realistic fixture and test updates

- **Shared fixture (`rs/moq-msf/fixtures/catalog-parity.json`)**:
  - Add one compact, realistic fixture next to `rs/moq-msf/fixtures/catalog-names.json` (roughly 25 to 35 representative cases, not an exhaustive IETF matrix), replayed by both:
    - Rust: a `shared_parity_fixtures` test in `rs/moq-mux/src/catalog/msf/consumer.rs` (`moq_msf::Catalog::<()>::from_str` -> `from_msf` -> `catalog.check_renditions()`), and note `fixtures/catalog-parity.json` in `rs/moq-msf/fuzz/README.md` (do not feed `refused` cases into `rs/moq-msf/src/fuzz.rs` `seeds()`, which asserts every seed is accepted by `Catalog::from_str`).
    - JS: a fixture loop in `js/watch/src/msf.test.ts` (`Msf.decode` -> `toHang` -> `Catalog.checkRenditions`).
  - Each case records `name`, `catalog` (covering both draft-00 and draft-01 shapes), optional `base`, and either `refused: true` or the expected normalized renditions (`video`, `audio`, `text` key fields: codec/format, container kind, sampleRate, numberOfChannels, description, delay, jitter, broadcast) and `syncInterval`.
  - Cover one realistic representative per divergence class from [#13513](https://github.com/moq-dev/moq/issues/13513):
    - Refused: missing audio rate/channels without init data (including `mp4a.67` without explicit params); malformed `OpusHead` / trailing bytes / malformed `AudioSpecificConfig`; CMAF without `initData`; CMAF video with non-init bytes or wrong codec sample entry (`avc1` vs `avc3`); non-base64 and unpadded base64 `initData`; missing video/audio codec; malformed structured codec (`avc1.zz`, `mp4a.40.zz`); out-of-range integers (`width: 4294967296`, `mpeg2tsPcrPid: 0`, `bitrate`/`generatedAt`/`mpeg2tsMuxRate`/`jitter`/`delay` past `2^53 - 1`); fractional integer count (`width: 1.5`); `null` optional field (`codec: null`, `maxGroupDuration: null`); video with `codec: ""` and `height: 0`; and a mixed catalog proving one malformed track refuses the whole catalog.
    - Accepted: `maxGroupDuration` setting `sync.interval` (including fractional ceiling, missing/zero omitting it, and ignoring text/unlisted/replaced tracks); CMAF video extracting `description` and CMAF audio (AAC `esds` and mono Opus `dOps`) deriving rate/channels; non-CMAF audio deriving from `OpusHead`, `AudioSpecificConfig` (including a non-LC/HE `mp4a.40.<N>` such as `mp4a.40.42`), and FLAC `STREAMINFO`; `channelConfig` over `u32::MAX` (`"4294967296"`) falling back to `initData`; `codec: ""` on video/audio/text; text with unsupported packaging (`eventtimeline` / unknown) kept as unknown container; `role: ""` with text codec (`vtt`) listed as text; `initData: ""` on non-CMAF video (empty `description`) and CMAF text; and `delay: 0` normalized to absent while `jitter: 0` stays `0`.
- **Update JS unit tests (`js/watch/src/msf.test.ts`, `js/watch/src/text/renderer.test.ts`, plus a captions UI test under `js/watch/src/ui/components/`)**:
  - Supply explicit `samplerate`/`channelConfig` (or valid `initData`) in unrelated warmup/delay/jitter/replacement tests that previously relied on the 48 kHz / 2 ch fallback defaults (lines 58-60, 84-109, 115-185, 429).
  - Flip `drops a cmaf rendition without a usable init segment` (lines 219-229) to assert whole-catalog refusal, and update the unsupported-text-packaging tests (lines 280-302) to assert unknown-container retention matching Rust.
  - Add a unit test verifying that an unknown-container text track (e.g. `eventtimeline` with `codec: "vtt"` and `delay`) is not `renderable()`, does not hold the playback clock in `Renderer`, does not show a dead CC button on its own, and is skipped by `captionsButton`/`captionsTab` in favor of a renderable `loc` VTT track.
- **Verification**:
  - Run Rust tests (`cargo test -p moq-msf -p moq-mux`), JS tests (`bun test` in `js/msf`, `js/hang`, `js/watch`), `just api-diff --deny` (confirming additive-only API impact), and `just ci`.

Public API: additive helper in `@moq/hang/cmaf` if exported (update `js/hang/api/cmaf.api.md`); `toHang` and `@moq/msf` public APIs stay unchanged. Wire: stricter MSF catalog acceptance parity across Rust and JavaScript (no change to serialized wire format).

## Closes

- [#13513](https://github.com/moq-dev/moq/issues/13513)

## Related

- [Retire the hand-written JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - later replaces hand-written `js/msf` with shared `.wasm`, keeping the shared parity fixture valuable across the migration
- [Replay catalog history in unbounded fMP4, MP4, H.264, and H.265 exports](/quest/0.22.x/mux-export-catalog-history.md) - also edits `rs/moq-mux/src/catalog/msf/consumer.rs`
- [Catalog finished tracks](/quest/0.23/catalog-finished-tracks.md) - also touches `rs/moq-mux` MSF catalog conversion
- [Shared corpora live in each crate's fixtures/](/quest/parked/corpus-fixtures.md) - places shared corpora under `rs/moq-msf/fixtures/`
