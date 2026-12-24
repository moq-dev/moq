# [XS] Honor opus.application in libavjs-webcodecs-polyfill

## Goal

The fallback Opus `AudioEncoder` polyfill honors `opus.application` (`"voip"`, `"audio"`, `"lowdelay"`) without rejecting `opus.signal`, and `moq` depends on the released `@kixelated/libavjs-webcodecs-polyfill` version.

Non-goals: implementing `opus.signal` in ffmpeg's libopus wrapper (ffmpeg exposes no `signal` option, so `signal` is documented as ignored rather than rejected), or changing native WebCodecs `AudioEncoder` behavior.

## Plan

Decided 2026-12-24 (maintainer): ✅ update and release `kixelated/libavjs-webcodecs-polyfill` to forward `opus.application` to libopus's `application` option while documenting `opus.signal` as ignored (without rejecting it), then bump `@kixelated/libavjs-webcodecs-polyfill` in `moq` (rejected: rejecting `opus.signal` in `isConfigSupported`, which would break `@moq/publish`'s `opusKindDefaults` voice/music presets).

Context: `@moq/publish`'s `opusKindDefaults` (`js/publish/src/audio/encoder.ts:1884-1893`) passes `{ application: "voip", signal: "voice" }` for `kind: "voice"` and `{ application: "audio", signal: "music" }` for `kind: "music"`. `@kixelated/libavjs-webcodecs-polyfill` `0.5.6` (pinned as `^0.5.6` in root `package.json:6`, `js/publish/package.json`, `js/watch/package.json`, and `js/browser/package.json`) maps `opus.frameDuration`, `opus.complexity`, `opus.packetlossperc`, `opus.useinbandfec`, and `opus.usedtx` in `src/audio-encoder.ts` but ignores `opus.application` and `opus.signal`.

1. **Upstream polyfill (`kixelated/libavjs-webcodecs-polyfill`)**:
   - Note: `kixelated/libavjs-webcodecs-polyfill` has GitHub issues disabled (`has_issues: false`), so no upstream issue is filed there.
   - Open a PR in `kixelated/libavjs-webcodecs-polyfill` updating `src/audio-encoder.ts` to accept `opus.application` (`"voip" | "audio" | "lowdelay"`) and `opus.signal` in `AudioEncoderConfig["opus"]`, forward `opus.application` to libopus's `application` encoder option, and document `opus.signal` as ignored without rejecting it in `isConfigSupported` or `configure`.
   - Once the upstream PR is open, add a `Maintainer (action)` wait for merging and publishing the new `@kixelated/libavjs-webcodecs-polyfill` release past `0.5.6` to npm (if the agent cannot publish it directly).

2. **Bump and verify in `moq`**:
   - Bump `@kixelated/libavjs-webcodecs-polyfill` in root `package.json`, `js/publish/package.json`, `js/watch/package.json`, `js/browser/package.json`, and root `bun.lock`.
   - Add or run a polyfill test in `js/publish` (or `js/browser`) confirming `AudioEncoder.configure({ codec: "opus", opus: { application: "voip", signal: "voice" } })` succeeds and encodes in `voip` mode rather than `audio` mode.
   - Public API: none. Wire: none.

## Closes

- [#13582](https://github.com/moq-dev/moq/issues/13582)
