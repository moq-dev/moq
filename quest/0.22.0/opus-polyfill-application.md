# [XS] Honor opus.application in libavjs-webcodecs-polyfill

## Goal

The fallback Opus `AudioEncoder` polyfill honors `opus.application` (`"voip"`, `"audio"`, `"lowdelay"`) without rejecting `opus.signal`, and `moq` depends on the released `@kixelated/libavjs-webcodecs-polyfill` version.

Non-goals: implementing `opus.signal` in ffmpeg's libopus wrapper (ffmpeg exposes no `signal` option, so `signal` is documented as ignored rather than rejected), or changing native WebCodecs `AudioEncoder` behavior.

## Plan

Decided 2026-12-24 (maintainer): ✅ update and release `kixelated/libavjs-webcodecs-polyfill` to forward `opus.application` to libopus's `application` option while documenting `opus.signal` as ignored (without rejecting it), then bump `@kixelated/libavjs-webcodecs-polyfill` in `moq` (rejected: rejecting `opus.signal` in `isConfigSupported`, which would break `@moq/publish`'s `opusKindDefaults` voice/music presets).

1. **Upstream (done, unpublished)**: [kixelated/libavjs-webcodecs-polyfill#2](https://github.com/kixelated/libavjs-webcodecs-polyfill/pull/2) forwards `opus.application`, documents `opus.signal` as ignored, and sets version `0.5.7`.
2. **Bump in `moq`** once `0.5.7` is on npm: raise `@kixelated/libavjs-webcodecs-polyfill` to `^0.5.7` in root `package.json`, `js/publish/package.json`, `js/watch/package.json`, and `js/browser/package.json`, and update `bun.lock`. The test in `js/browser/src/libav.test.ts` ("the fallback encodes Opus for the requested application") fails on `0.5.6` and passes on `0.5.7`.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): merge [kixelated/libavjs-webcodecs-polyfill#2](https://github.com/kixelated/libavjs-webcodecs-polyfill/pull/2), then run `npm ci && npm run build && npm publish` from its `master` with an npm login that can publish to `@kixelated`. Verify with `npm view @kixelated/libavjs-webcodecs-polyfill version`, which should print `0.5.7`.

## Closes

- [#13582](https://github.com/moq-dev/moq/issues/13582)
