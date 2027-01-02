---
title: "@moq/watch"
description: Subscribe, decode, and render live broadcasts in the browser
---

# @moq/watch

[![npm](https://img.shields.io/npm/v/@moq/watch)](https://www.npmjs.com/package/@moq/watch)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/watch)

Browser media player: subscribes to a broadcast, picks the best rendition for the canvas size and bandwidth, decodes with WebCodecs (with `@moq/libav` fallback for audio), renders to WebGPU or Canvas2D, and keeps audio, video, and captions synced at your chosen latency.

```html
<script type="module">
    import "@moq/watch/element";
    import "@moq/watch/ui";       // optional control overlay
</script>

<moq-watch-ui>
    <moq-watch url="https://relay.example.com/anon" name="room/alice.hang">
        <canvas></canvas>
    </moq-watch>
</moq-watch-ui>
```

## Attributes

| Attribute | Purpose |
| --- | --- |
| `url`, `name` | Relay URL and broadcast name. Set `el.connection = sharedConnection` when authentication or token rotation is needed. |
| `paused`, `muted`, `volume` | Playback controls. |
| `mode`, `archive` | `"live"` (default) or `"dvr"` to pause and seek, and the name of an archive for older history; see [Rewinding](#rewinding). |
| `speed` | How fast [DVR playback](#playback-speed) moves: any positive finite number, `1` by default. Silent at any other speed. |
| `delay` | Target latency behind live: `"auto"` (default, adaptive up to 10s; see [Audio jitter](/concept/audio-jitter)), a duration like `"300ms"`, or `"instant"` (paint video immediately, no audio). Bound automatic delay with `delay-min` and `delay-max`. |
| `lookahead` | Buffer ahead of live for faster-than-real-time bursts (e.g., TTS); see [Buffered playback](#buffered-playback). |
| `stretch` | Max audio lag before skipping onto the clock (`"200ms"` default; `"0"` disables time-stretching). |
| `captions` | Active caption/transcript track ID; see [Captions](#captions). `vtt`, `ttml`, `utf8`, `transcript` and `cea608` tracks in a `legacy`, `loc`, `raw` or `cts` container draw; any other track is listed but draws nothing. |
| `visible` | Only download video while visible in/near the viewport (default `"20%"`). |
| `backend` | Canvas renderer: `"auto"` (default: WebGPU then Canvas2D), `"webgpu"`, or `"2d"`. |
| `follow` | Follow announcements and publisher restarts (default on). |
| `catalog-format` | `"hang"`, `"msf"`, or `"manual"` (auto-detected from name by default). |
| `video-priority`, `audio-priority` | Signed MoQ subscription priorities (`-128..127`) for video and audio tracks. |
| `versions` | Comma-separated protocol version override. |
| `echo` | Viewer name for publishing playback [feedback](/concept/stats#media-reports) when solicited by the catalog. Deprecated: 0.23.0 replaces it with `feedback`. |
| `out-of-sync` | Read-only. Set when a player inside [`<moq-sync>`](#playing-in-step) plays independently. |

Every setting mirrors a reactive JS property. Removing `<moq-watch>` suspends it; call `el.close()` to tear it down permanently. Assign `el.connection = sharedConnection` to share an existing `Moq.Connection` (for example one managing rotating tokens).

### State

`el.out.state` (and `player.out.state`) says what the player is doing as one plain value, enough to draw your own status overlay from; `<moq-watch-ui>` uses nothing else. Branch on its `kind`: `idle`, `connecting`, `offline`, `loading`, `paused`, `buffering` (with a `cause`), `playing`, `unsupported`, or `failed` (with a `source`). It survives `JSON.stringify` and `postMessage`.

```ts
el.out.state.subscribe((state) => {
	if (state.kind === "buffering") console.log("waiting on", state.cause);
	if (state.kind === "failed") console.log(state.source, "failed:", state.message);
});
```

On `paused`, `buffering`, and `playing`, `live` is false while `mode="dvr"` plays history; on `buffering` and `playing`, `audioBlocked` is true until a gesture unlocks audio and `videoHidden` says why hidden video is not downloading. The signals behind it stay available, such as `el.broadcast.out.status` and `el.video.out.error`.

### Quality

`el.out.quality` (and `player.out.quality`) is a plain-data snapshot of selected media, transport
measurements, and `Hang.Health.viewer` evidence. Its verdict is gated by `el.out.state`, so failed
players are unhealthy and paused or offline players remain unknown. It is demand-driven. Subscribe
to it or read it through a reactive effect while the snapshot is needed. With no readers it does no
health reports or probe work, and `peek()` returns the current state-gated placeholder.

```ts
el.out.quality.subscribe((quality) => {
	console.log(quality.verdict, quality.video?.bitrateBps, quality.audio?.underruns);
});
```

## WebGPU or Canvas2D

`backend="auto"` uses WebGPU (zero-copy `VideoFrame` import with proper sRGB/Display P3 color handling) where available and falls back to Canvas2D otherwise. Lost GPU contexts recover automatically.

## Autoplay

Browsers block audible autoplay until the viewer interacts with the page. Unmuted video plays silently meanwhile, and `<moq-watch-ui>` shows a "Tap for sound" button; without it, check `el.audio.out.blocked`. The first tap or key press anywhere on the page starts the audio.

## Decoder errors

A failed video decoder restarts at the next keyframe. If it fails again, automatic quality moves to another rendition, while a pinned one (`target.name`) stays selected. Once nothing is left to try, `el.video.out.error` is set and `<moq-watch-ui>` shows a Retry button. An audio decoder error is final until another source or rendition is selected. `el.audio.out.error` also reports an `AudioContext` or worklet that failed to load, until the audio graph is rebuilt, such as by disabling and re-enabling the player.

## Feedback

When a publisher sets `echo-path` in its catalog, setting `echo="alice"` on `<moq-watch>` publishes `<echo-path>/alice.echo` with decode, stall, and transport metrics (the viewer's token must allow publishing there). For local playback health, use the demand-driven `player.out.quality` snapshot. `player.feedback()` remains available when an application needs to build its own echo report.

## Playing in step

Import `@moq/watch/element` and wrap the players in `<moq-sync>` to show the same capture instant across cameras.

```html
<moq-sync cap="1s" style="display: grid; grid-template-columns: 1fr 1fr">
    <moq-watch url="https://relay.example.com/anon" name="site/gate.hang" muted><canvas></canvas></moq-watch>
    <moq-watch url="https://relay.example.com/anon" name="site/yard.hang" muted><canvas></canvas></moq-watch>
</moq-sync>
```

The nearest enclosing `<moq-sync>` groups players, including those in slots and shadow roots. It uses `display: contents` by default. Each broadcast's [`sync.clock`](/lib/js/hang#wall-clock) maps media timestamps to capture times. The publishers' clocks must agree. The viewer's wall clock never enters the comparison.

The group replaces each member's delay, including automatic bounds, while they play together. With `delay="auto"` (the default), each player contributes its own jitter and presentation costs. A fixed duration like `delay="200ms"` replaces those costs, subject to the [caption delay](#captions). Faster paths hold the additional time needed to match slower ones. Each player keeps its own mute control.

`cap` limits how far each player can trail its fastest arrival. Choose a positive duration up to the default of 10 seconds. The group picks the earliest playhead that fits the most players, favoring players already in step and then the first linked in a tie. An inaccurate publisher clock can shift playback within this cap. Suspended tiles stop holding the playhead back, and new arrivals can join without waiting for the whole group.

A player missing a clock or outside the cap plays at its own delay and carries `out-of-sync` until it can rejoin. DVR mode, `delay="instant"` and nonzero `lookahead` are incompatible with the shared live clock. These players also play independently and report an error. A group delay larger than its cap prevents everyone from joining.

For [programmatic playback](#without-the-element), pass the same `timeline` to each player, or use `<moq-sync>`'s `timeline` property to join an existing group.

```ts
import * as Moq from "@moq/net";
import * as Watch from "@moq/watch";

const timeline = new Watch.Timeline({ cap: Watch.Clock.Duration.secs(1) });
const players = ["site/gate.hang", "site/yard.hang"].map((name, index) =>
    new Watch.Player({ connection, name: Moq.Path.from(name), timeline, video: { canvas: canvases[index] } }),
);
// When done, close each player and then call timeline.close().
```

Read `player.sync.out.timeline` for the current state. Its `kind` is `joined` when the group delay applies (including startup), `apart` when the player runs independently within the group, or `none` without an open timeline. An `apart` state includes an `error` if the settings conflict. Closing a timeline releases its members to play independently.

## Binding from a framework

In SSR frameworks (Next.js, SvelteKit, Nuxt), import the element on the client and wait for registration before accessing its JS properties (see [Framework Integration](/lib/js/frameworks) for React, Vue, and Svelte wrappers):

```ts
await import("@moq/watch/element");
await customElements.whenDefined("moq-watch");
el.broadcast.out.catalog.subscribe(handler);
```

## Captions

When the selected caption track declares jitter, the player allows for the whole fragment to arrive together. Even with a fixed delay, it holds at least the track's declared delay plus jitter, up to 10 seconds. A longer fixed delay still applies. Automatic bounds and `"instant"` keep their usual behavior.

Watch `el.text.out.available` to discover caption or transcript tracks dynamically (including ones added later via catalog `include`):

```ts
import "@moq/watch/element";

// Run after the element module has loaded and <moq-watch> has mounted.
const el = document.querySelector("moq-watch");
if (!el) throw new Error("Missing <moq-watch> element");

const dispose = el.signals.run((effect) => {
    if (el.captions) return;
    const available = effect.get(el.text.out.available);
    const [id] = Object.entries(available).find(([, config]) => config.format === "transcript") ?? [];
    if (id) el.captions = id;
});
```

Call `dispose()` on unmount.

## Custom tracks

Subscribe to custom catalog sections with `@moq/json`:

```ts
import * as Json from "@moq/json";
import "@moq/watch/element";
import { Hang } from "@moq/watch";

// Run after the element module has loaded and the node has mounted.
const el = document.querySelector("moq-watch");
if (!el) throw new Error("Missing <moq-watch> element");

const dispose = el.signals.run((effect) => {
    const catalog = effect.get(el.broadcast.out.catalog) as { metadata?: unknown } | undefined;
    const active = effect.get(el.broadcast.out.active);

    const metadata = catalog?.metadata;
    if (metadata !== undefined &&
        (!Array.isArray(metadata) || !metadata.every((name): name is string => typeof name === "string"))) {
        throw new Error("Expected metadata to be an array of track names");
    }
    const name = metadata?.[0];
    if (!active || !name) return;

    const consumer = new Json.Snapshot.Consumer<unknown>({
        track: active.track(name),
        subscription: { ranges: [{ start: { live: { min: null } }, priority: Hang.Catalog.PRIORITY.catalog }] },
    });
    effect.cleanup(() => consumer.close());
    effect.spawn(async () => {
        for (;;) {
            const state = await effect.race([consumer.latest()]);
            if (state === undefined) break;
            console.log("metadata", state.value);
        }
    });
});
```

This consumer joins at the live edge and `consumer.latest()` skips older buffered states. To keep every intermediate state, read with `consumer.next()`, pass the player's delay as `delay`, and call `consumer.setDelay(delay)` as it changes. Call `dispose()` on unmount.

## Without the element

Use `Watch.Player` directly for headless or programmatic playback:

```ts
import * as Moq from "@moq/net";
import * as Watch from "@moq/watch";

// Shared with every other component pointed at the same relay; the broadcast
// handle reads from its origin and requests again on each announcement, so it
// follows reconnects and restarts.
const connection = new Moq.Connection({ url: new URL("https://relay.example.com/anon") });
const player = new Watch.Player({
    connection,
    name: Moq.Path.from("alice.hang"),
    video: { canvas },
});
player.controls.audio.volume.set(0.8);
// Call player.close() when playback ends.
```

Players given the same `connection` share its receive bandwidth estimate instead of competing for the whole link. To play without one, pass an `origin` (with optional `viewers`), or the `broadcast` you already hold; exactly one of the three.

Every setting is a writable signal on `player.controls`, seeded by the prop of the same name: `mode`, `paused`, `delay`, and the rest at the top, then `video`, `audio`, and `text`. Pass a `Signal` as the prop to share your own, such as one `muted` across a grid of players. `controls.audio.pan` places a player between the left (`-1`) and right (`1`) speakers.

Selection prices a rendition at its catalog `bitrate`. Without one it assumes a typical rate for the coded size (about 6 Mb/s for 1080p30 H.264), raised to what the media is measured to need once it plays.

### Custom rendering

To draw frames into your own compositor or WebGL/WebGPU scene, pass `video: { visible: "always" }` and borrow the latest frame:

```ts
const scope = new Watch.Signals.Effect();
const latest = Watch.latestFrame(scope, player.video.frames);
// In each paint, draw latest.peek() if defined. Call scope.close() when done.
```

For worker rendering, subscribe to `player.video.frames.subscribe(scope)`, transfer each `VideoFrame` explicitly with `worker.postMessage(frame, [frame])`, and `close()` every frame after drawing.

## Catching up

See [Audio jitter](/concept/audio-jitter) for how `delay="auto"` and `stretch` handle stalls and latency recovery.

## Buffered playback

For content emitted faster than real time (such as AI voice/TTS bursts with future timestamps), set `lookahead` so the player asks for the oldest group first and paces output at normal speed instead of skipping to the newest frame. The order needs `moq-lite-07` on every hop, and a relay also serving live viewers at the same priority may still send newest first:

```html
<moq-watch url="..." name="bot/tts.hang" delay="100ms" lookahead="30s"></moq-watch>
```

Call `el.reset()` to interrupt buffered playback and re-anchor at the first frame received afterwards, such as on a user barge-in. It drops every frame already received. Declared pauses preserve buffered audio and do not need reset. Keep `lookahead` at `0` for normal live streams.

## Rewinding

In `mode="dvr"`, `el.seek(time)` plays history. The live broadcast answers within its tracks' max age. Name an [archive](/concept/archives) to go back further:

```html
<moq-watch url="..." name="room/alice.hang" archive="archive/alice"></moq-watch>
```

Both `mode` and `archive` can change at any time, as attributes or as properties:

```ts
import { Clock } from "@moq/watch";
import type MoqWatch from "@moq/watch/element";

const el = document.querySelector("moq-watch") as MoqWatch;
el.mode = "dvr";
el.seek(Clock.wall().sub(Clock.Duration.secs(3600))); // an hour ago
el.mode = "live"; // back to the live edge
```

`seek` takes a wall-clock `Clock.Wall`, placed by the catalog's `sync.clock`, or a media time as a `Clock.Duration` on the timeline `el.sync.now()` reports. The clock also aligns an archive whose timeline differs from the live one; without a clock on both, they are taken to share one. `el.out.broadcast` is the broadcast being played.

## Playback speed

In DVR mode, `speed` on `<moq-watch>` (`controls.speed` on it and on `Watch.Player`) sets how fast the playhead moves, without jumping when it changes. Audio downloads and plays only at `1`. `<moq-watch-ui>` offers a speed picker in its settings.

- **Up to 4x** plays every picture, reading further ahead and taking a lighter rendition when bandwidth or the decoder falls short.
- **Faster, or when even the lightest rendition can't keep up,** shows up to four pictures a second along the playhead: stills from the catalog's `thumbnail` track, or keyframes of the lightest rendition where no still covers it.

A fast playhead that reaches the live edge, or the end of a finished recording, continues at normal speed with audio. `speed` keeps the value you set, and applies again after a seek, another broadcast or a new `speed`.

Fast playback expects `moq-lite-07` (the default). An older relay can't send timestamps without their media, so finding the live edge there also downloads media the playhead passes over. It also doesn't say where the newest group stands, so speeding up within that group can step back to its start and return to normal speed early.

## Hosted assets

Host the package's assets on your origin when either applies:

- **Bundled apps** (Vite, Next.js, webpack, esbuild, Bun) that support browsers without native `AudioDecoder`. Bundlers leave the libav fallback's worker and WebAssembly files behind, so its audio fails to load.
- **Strict CSP** that disallows `blob:`, which audio worklets load from by default.

Copy `node_modules/@moq/watch/assets/*` to a static folder (re-copy on upgrades) and configure the base URL before playback:

```ts
import * as Watch from "@moq/watch";

Watch.assets("/moq/");
```

For the libav fallback under a strict CSP, also allow `'wasm-unsafe-eval'` in `script-src`.

Even with hosted assets, the WebSocket fallback tries to start a `blob:` worker when the send buffer fills in a hidden tab. If CSP blocks it, socket activity and page timers still wake the sender, but queued messages can take longer to send.
