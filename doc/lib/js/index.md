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
| [`@moq/net`](/lib/js/net) | Core pub/sub: connections, origins, broadcasts, tracks, groups, frames, discovery. |
| [`@moq/hang`](/lib/js/hang) | Media catalog schemas, containers (`legacy`, `loc`, `cmaf`), and wall-clock helpers. |
| [`@moq/watch`](/lib/js/watch) | Subscribe, decode, and render media (`<moq-watch>` + optional UI overlay). |
| [`@moq/publish`](/lib/js/publish) | Capture, encode, and publish media (`<moq-publish>` + optional UI overlay). |
| [`@moq/room`](/lib/js/room) | Headless conferencing rooms: roster, local camera/screen, remote players, chat. |
| [`@moq/json`](/lib/js/json) | JSON tracks: snapshots with merge-patch deltas, append streams, sliding windows. |
| [`@moq/auth`](/lib/js/auth) | Relay auth contract schemas and JWT signing/verification. |
| [`@moq/signals`](/lib/js/signals) | Reactive primitives powering all `@moq/*` state. |
| [`@moq/clock`](/lib/js/clock) | Typed `Duration`, `Instant`, `Wall`, and deterministic test clock. |
| [`@moq/qmux`](https://www.npmjs.com/package/@moq/qmux) | QMux WebSocket fallback transport (used automatically by `@moq/net`). |
| [`@moq/libav`](/lib/js/api/libav) | Opus/AAC WebCodecs fallback loaded automatically where `AudioDecoder` is missing (LGPL-2.1+). |
| [`@moq/msf`](/lib/js/api/msf) | IETF MSF catalog support. |
| [`@moq/obs`](https://github.com/moq-dev/obs/tree/main/js) | Configure a user's local OBS Studio for MoQ from a web page. |
| [`@moq/e2ee`](https://github.com/moq-dev/moq/tree/main/js/e2ee) | Experimental end-to-end encryption (workspace-only). |

## Web components

No framework or build step required:

```html
<script type="module">
    import "https://esm.sh/@moq/watch/element";
    import "https://esm.sh/@moq/publish/element";
</script>

<moq-publish url="https://relay.example.com/anon" name="room/alice.hang" source="camera">
    <video muted autoplay></video>
</moq-publish>

<moq-watch url="https://relay.example.com/anon" name="room/alice.hang">
    <canvas></canvas>
</moq-watch>
```

With a bundler, run `bun add @moq/watch @moq/publish` and import `/element` (and optionally `/ui` for controls). Every HTML attribute mirrors a reactive JS property, and the underlying pipelines (`broadcast`, `video`, `audio`, `signals`) are exposed directly. See [Framework Integration](/lib/js/frameworks) for React, Next.js, Vue, Nuxt, and Svelte examples.

## Browser support

| Browser | Transport |
| --- | --- |
| Chrome, Edge 97+ | WebTransport (QUIC) |
| Firefox 153+ | WebTransport (older Firefox uses WebSocket fallback) |
| Safari / iOS (WebKit) | Automatic WebSocket fallback |
| Anything else | Automatic WebSocket fallback (subject to TCP head-of-line blocking) |

Outside `localhost`, WebTransport requires a publicly trusted TLS certificate (or pinned fingerprint). Use `<moq-watch-support>` and `<moq-publish-support>` to inspect WebCodecs support at runtime.

## Server-side

`@moq/net` runs in Bun, Node 21+, and Deno over WebSocket out of the box (install [`@moq/web-transport`](https://www.npmjs.com/package/@moq/web-transport) for native QUIC). `@moq/watch` and `@moq/publish` are browser-only.
