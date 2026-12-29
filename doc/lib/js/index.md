---
title: TypeScript
description: Browser and JS/TS packages published as @moq/* on npm
---

# TypeScript

From-scratch TypeScript implementation built on WebTransport, WebCodecs, and WebAudio (with automatic WebSocket fallback). `@moq/net` also runs in Node, Bun, and Deno.

Start with the [web components](#web-components) for media playback or publishing, [`@moq/room`](/lib/js/room) for multi-party meetings, or [`@moq/net`](/lib/js/net) for custom data. See [Examples](/setup/examples) and the [API reference](/lib/js/api/).

## Packages

| Package | Purpose |
| --- | --- |
| [`@moq/net`](/lib/js/net) | Core pub/sub: connections, origins, broadcasts, tracks, groups, frames, discovery (`@moq/net/prefix` for prefix matching). |
| [`@moq/hang`](/lib/js/hang) | Media catalog schemas, containers (`legacy`, `loc`, `cmaf`), and wall-clock helpers. |
| [`@moq/watch`](/lib/js/watch) | Subscribe, decode, and render media (`<moq-watch>` + optional UI overlay). |
| [`@moq/publish`](/lib/js/publish) | Capture, encode, and publish media (`<moq-publish>` + optional UI overlay). |
| [`@moq/room`](/lib/js/room) | Headless conferencing rooms: roster, local camera/screen, remote players, chat. |
| [`@moq/json`](/lib/js/json) | JSON tracks: snapshots with merge-patch deltas, append streams, sliding windows. |
| [`@moq/auth`](/lib/js/auth) | Relay auth contract schemas and JWT signing/verification. |
| [`@moq/signals`](/lib/js/signals) | Reactive primitives powering all `@moq/*` state. |
| [`@moq/clock`](/lib/js/clock) | Typed `Duration`, `Instant`, `Wall`, and deterministic test clock. |
| [`@moq/qmux`](/lib/js/api/qmux) | QMux WebSocket fallback transport (used automatically by `@moq/net`). |
| [`@moq/libav`](/lib/js/api/libav) | Opus/AAC WebCodecs fallback loaded automatically where `AudioDecoder` is missing (LGPL-2.1+). |
| [`@moq/msf`](/lib/js/api/msf) | IETF MSF catalog support. |
| [`@moq/obs`](https://github.com/moq-dev/obs/tree/main/js) | Configure a user's local OBS Studio for MoQ from a web page. |

## Web components

No framework or build step required. This page plays a public test stream and publishes your camera:

```html
<script type="module">
    import "https://esm.sh/@moq/watch/element";
    import "https://esm.sh/@moq/publish/element";
</script>

<moq-watch url="https://cdn.moq.dev/demo" name="bbb.hang" muted>
    <canvas></canvas>
</moq-watch>

<moq-publish url="https://cdn.moq.dev/anon" name="my-room/camera.hang" source="camera">
    <video muted autoplay></video>
</moq-publish>
```

Anything on `/anon` is public, so pick your own name. To watch your camera, point a `<moq-watch>` at the same `url` and `name`.

With a bundler, run `bun add @moq/watch @moq/publish` and import `/element` (and optionally `/ui` for controls). Every HTML attribute mirrors a reactive JS property, and the underlying pipelines (`broadcast`, `video`, `audio`, `signals`) are exposed directly. See [Framework Integration](/lib/js/frameworks) for React, Next.js, Vue, Nuxt, and Svelte examples.

## Browser support

| Browser | Transport |
| --- | --- |
| Chrome, Edge 119+ | WebTransport (QUIC) |
| Firefox 124+ | WebSocket fallback (WebTransport from 153+) |
| Safari / iOS (WebKit) 17.4+ | Automatic WebSocket fallback |

Outside `localhost`, WebTransport requires a publicly trusted TLS certificate (or pinned fingerprint). Use `<moq-watch-support>` and `<moq-publish-support>` to inspect WebCodecs support at runtime.

Browsers below these floors are unsupported because the packages use `Promise.withResolvers` and `AbortSignal.any` unconditionally.

## Server-side

`@moq/net` runs in Node 22+, Bun, and Deno over WebSocket out of the box (install [`@moq/web-transport`](https://www.npmjs.com/package/@moq/web-transport) for native QUIC). The types of `@moq/net` itself need no `"DOM"` in your `lib`. `@moq/watch` and `@moq/publish` are browser-only.
