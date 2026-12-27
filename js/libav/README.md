# @moq/libav

[libav.js](https://github.com/Yahweasel/libav.js) built to decode Opus and AAC, for the WebCodecs polyfill [`@moq/watch`](https://www.npmjs.com/package/@moq/watch) and [`@moq/publish`](https://www.npmjs.com/package/@moq/publish) load when a browser has no native `AudioDecoder` or `AudioEncoder`.

libav.js publishes no variant that decodes AAC, so this is its `opus-af` variant plus ffmpeg's native AAC parser and decoder. Only the single-threaded WebAssembly target ships.

```ts
import LibAV from "@moq/libav";
import * as Polyfill from "@kixelated/libavjs-webcodecs-polyfill";

await Polyfill.load({ LibAV, polyfill: true });
```

Most apps never import this directly: `@moq/watch` and `@moq/publish` load it as their WebCodecs fallback.

It loads a worker and WebAssembly from beside its own module, a path app bundlers may not keep. `@moq/watch` and `@moq/publish` ship both in their `assets/`, so a bundled app, or a page under a strict CSP, that hosts those and calls their `assets()` points the polyfill at its own copies.

## Building

`dist/` is a Nix build output, not committed. The workspace's `bun install` builds it through the root `postinstall`, or rebuild it alone:

```bash
bun run --cwd js/libav build
```

Without Nix on `PATH`, as on Windows, the build unpacks the published `@moq/libav` of the same version instead, and fails if npm doesn't have that version yet.

The derivation is [`package.nix`](https://github.com/moq-dev/moq/blob/main/js/libav/package.nix): libav.js v6.10.9.0 with ffmpeg 9.0, Opus 1.6.1, and emfiberthreads 1.3, compiled with the emscripten from the flake's nixpkgs.

## License

LGPL-2.1-or-later, from ffmpeg. The corresponding source is libav.js v6.10.9.0 and the tarballs `package.nix` pins; the license texts of every component are embedded in the built JavaScript.
