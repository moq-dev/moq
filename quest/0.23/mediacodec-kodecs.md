# [M] Adopt kodecs-mediacodec in moq-video and raise Android minSdk to 28

## Goal

Replace `rs/moq-video`'s hand-written Android MediaCodec encode and decode backends (`rs/moq-video/src/encode/backend/mediacodec.rs` and `rs/moq-video/src/decode/backend/mediacodec.rs`) with published `kodecs-mediacodec` from `moq-dev/kodecs`, fixing both silent corruptions found on Pixel 8a ([#15088](https://github.com/moq-dev/moq/issues/15088): tightly packed NV12 input ignoring codec `stride` / `slice-height`, and `drain()` releasing decoded buffers without checking for a free `ImageReader` slot) and raising Android `minSdk` in `kt/` from 26 to 28 (`AMediaCodec_getInputFormat`).

Non-goals: keeping an API 26 Android floor for MediaCodec encoding (cannot determine input stride/slice-height without guessing); implementing Android 10–11 (API 29–30) `AMediaCodec_createInputSurface` encoding here (tracked upstream in [moq-dev/kodecs#956](https://github.com/moq-dev/kodecs/issues/956)); changing non-Android video backends.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` `0.23` audit of [#15088](https://github.com/moq-dev/moq/issues/15088)): ✅ adopt published `kodecs-mediacodec` in `0.23` and bump `kt/` `minSdk` from 26 to 28 (breaking runtime floor raise per `RELEASE.md`, honoring `AGENTS.md`'s preference for `kodecs-*` media crates over duplicate backends; rejected: fixing `rs/moq-video`'s copy in place without adopting `kodecs-mediacodec`; deferring `#15088` to `0.24`).

Baseline verified in [#15088](https://github.com/moq-dev/moq/issues/15088):
- `rs/moq-video/src/encode/backend/mediacodec.rs:612-617` (`fill_nv12`) writes tightly packed NV12, displacing chroma on 1080p (Pixel 8a asks for 1088 rows) and shearing unaligned dimensions (e.g. 326×246 expecting stride 384 / 256 rows).
- `rs/moq-video/src/decode/backend/mediacodec.rs:326-331` (`drain`) releases output buffers without checking whether an `ImageReader` slot is free, silently discarding up to 35 consecutive H.264 pictures even with `allow-frame-drop = 0`.
- API 29–30 stock Codec2 caveat (`moq-dev/kodecs#955` / `#956`): stock Codec2 on Android 10–11 omits `stride`/`slice-height` from `AMediaCodec_getInputFormat`, so `Encoder::new` fails loudly (falling back to OpenH264 under `Auto`) rather than silently corrupting output until surface input lands upstream.

Steps:
1. **Adopt `kodecs-mediacodec` (`Cargo.toml`, `rs/moq-video/`)**:
   - Add published `kodecs-mediacodec` to workspace `Cargo.toml` and `rs/moq-video/Cargo.toml` (updating `Cargo.lock` and keeping `kodecs-mediacodec` internal behind `moq-video` types).
   - Rewire `rs/moq-video/src/{encode,decode}/backend/mediacodec.rs` onto `kodecs-mediacodec` and delete duplicated NDK MediaCodec plumbing, preserving `Auto` fallback to software encoding when `Encoder::new` fails loudly on API 29–30 Codec2 encoders and preserving bounded `ImageReader` slot backpressure (no silent picture drops when all slots are held).
2. **Raise Android `minSdk` 26 → 28 (`kt/`, `rs/moq-android-test/`, docs)**:
   - Bump `minSdk` from `26` to `28` across `kt/` Gradle configs (`kt/moq`, `kt/moq-ffi`, `kt/android-test`), Android NDK link targets / CI manifests, and docs (`doc/lib/kt/`, `kt/README.md`).
   - Record the `minSdk` 26 → 28 floor raise and API 29–30 `Auto` fallback note in the PR's `## Impact` (for `kt/moq/MIGRATE.md` and `rs/moq-video/MIGRATE.md` at cut time) and mark the PR title `!`.
3. **Device and unit verification**:
   - Add Android device tests in `rs/moq-android-test` / `kt/android-test` covering padded 1080p (1088 slice-height) and odd/unaligned encode dimensions (pixel-level round-trip) plus holding all `ImageReader` slots during decode to confirm zero silently dropped pictures.
   - Run `just rs android-test`, `just kt android-test` (on an Android device/emulator host), `just check`, and `just ci`.

Public API: breaking runtime floor raise in Kotlin/Android (`minSdk` 26 → 28; no Rust/Kotlin method signature break). Wire: none.

## Waiting

- moq-dev/kodecs: publish `kodecs-mediacodec` to crates.io carrying the stride/slice-height and `ImageReader` slot-backpressure fixes (`moq-dev/kodecs#955`). Check: `gh release list -R moq-dev/kodecs --limit 30 | grep kodecs-mediacodec` (and `cargo info kodecs-mediacodec` succeeds).

## Closes

- [#15088](https://github.com/moq-dev/moq/issues/15088)

## Related

- [moq-dev/kodecs#956](https://github.com/moq-dev/kodecs/issues/956) - upstream Android 10–11 (API 29–30) surface input follow-up
