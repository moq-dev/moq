---
title: "@moq/publish"
description: Capture, encode, and publish live media from the browser
---

# @moq/publish

[![npm](https://img.shields.io/npm/v/@moq/publish)](https://www.npmjs.com/package/@moq/publish)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/publish)

Browser media publisher: captures camera, microphone, screen, or file, encodes with WebCodecs (with `@moq/libav` fallback for Opus), writes the `hang` catalog, and publishes over MoQ.

```html
<script type="module">
    import "@moq/publish/element";
    import "@moq/publish/ui";     // optional device picker and controls
</script>

<moq-publish-ui>
    <moq-publish url="https://relay.example.com/anon" name="room/alice.hang" source="camera">
        <video muted autoplay></video>
    </moq-publish>
</moq-publish-ui>
```

## Attributes

| Attribute | Purpose |
| --- | --- |
| `url`, `name` | Relay URL and broadcast name. Set `el.connection = sharedConnection` when authentication or token rotation is needed. |
| `source` | `"camera"`, `"microphone"`, `"screen"`, or `"file"`. |
| `muted`, `visible` | Pause audio (`muted`) or video (`visible="never"`). Muted microphones stay subscribed so viewers hear comfort noise and instant unmute. |
| `idle` | `"hold"` (default: keep camera/mic open for instant resume) or `"release"` (close devices when muted/hidden). |
| `preview` | `"source"` (default) shows the captured video. `"none"` hides the preview. File previews require a nested `<canvas>`. |
| `backend` | Canvas preview renderer (`"auto"`, `"webgpu"`, `"2d"`); see [WebGPU or Canvas2D](/lib/js/watch#webgpu-or-canvas2d). |
| `announce` | `"source"` (default: announce once media is live). Camera and microphone sources stay announced across capture gaps while selected. |
| `versions` | Comma-separated protocol version override. |
| `stats`, `echo-path` | Publish publisher stats (`stats.json`), and solicit viewer [feedback](/concept/stats#media-reports) under this relative path. `echo-path` is deprecated: 0.23.0 replaces it with `feedback-path`. |

Every attribute mirrors a reactive JS property. Removing `<moq-publish>` suspends it; call `el.close()` to release devices and connections permanently. Assign `el.connection = sharedConnection` to reuse an existing `Moq.Connection`. `el.sources.video` and `el.sources.audio` are signals holding the selected source: `el.sources.video.peek()?.out.state.peek().kind` is `off`, `prompting`, `live`, or `ended`. After a selected camera or microphone fails, call its `retry()`. If the camera fails to start, the element clears `source`. Set `el.source = "camera"` to try again.

## Stats and feedback

Add `stats` to publish a live `stats.json` track (frames, bytes, keyframes, encoder skips, target bitrate, RTT) and `echo-path="viewers"` to invite `<moq-watch echo="alice">` viewers to publish feedback under `<parent>/viewers/alice.echo`. Grant viewers publish access under that prefix. `.echo` feedback is deprecated: 0.23.0 replaces it with `feedback` over `LISTEN`/`PUBLISH`.

## Encoding

- **Video**: encodes continuously while enabled so late joiners have recent history (`onDemand: "all"` on `Publish.Broadcast` gates video on subscriber demand instead). Adapts bitrate automatically to the connection's send estimate, and backs off while the uplink holds a queue, dropping frames when the encoder can't compress a scene that far. When the uplink slows so much that video already queued would arrive late, it drops that group and restarts on a keyframe.
- **Audio**: buffers raw PCM while unwatched, up to the broadcast's `maxAge` (30s by default), and encodes on demand when a subscriber joins (`onDemand: "off"` encodes continuously). Voice sources automatically silence-gate during pauses so listeners play comfort noise; use Opus for instant mute/unmute transitions. When a config change replaces an audio track, the old one keeps playing until its subscribers move over, for at most 10 seconds.
- **Groups & sync**: video groups on keyframes (with automatic refresh for late joiners); audio packs ~100 ms per group (`config.join`). All tracks share `Publish.MediaClock.now()`, mapped to UTC via `sync.clock`.

## Custom tracks

Publish custom tracks alongside media by reacting to `broadcast.out.active` and adding your section to `broadcast.catalog`:

```ts
import * as Json from "@moq/json";
import * as Moq from "@moq/net";

signals.run((effect) => {
    const net = effect.get(broadcast.out.active);
    if (!net) return;

    // A live track always serves and keeps its newest group, so a late viewer
    // still replays the last value. Each value is stamped with when it was
    // written, so the track declares a timescale.
    const track = net.createTrack("meta.json", { timescale: Moq.Time.Timescale.MILLI });
    // Undefined while a live track already holds the name.
    if (!track) return;
    effect.cleanup(() => {
        track.finish();
        track.close();
    });

    const meta = new Json.Snapshot.Producer<Meta>({ track });
    meta.update(current, Json.next(track, Moq.Time.Timestamp.fromInstant(Moq.Clock.now())));
});
```

```ts
broadcast.catalog.mutate((catalog) => {
    (catalog as Catalog.Root & { metadata?: string[] }).metadata = ["meta.json"];
});
```

## Without the element

Use `Publish.Broadcast` directly for simulcast, custom pipelines, or headless control:

```ts
import * as Moq from "@moq/net";
import * as Publish from "@moq/publish";

// Shared with every other component pointed at the same relay; its origin holds
// the broadcasts, so they survive a reconnect.
const connection = new Moq.Connection({ url: new URL("https://relay.example.com/anon") });

const camera = new Publish.Source.Camera({ enabled: true });
const microphone = new Publish.Source.Microphone({ enabled: true });
const video = new Publish.Signals.Computed((effect) => effect.get(camera.out.source)?.video);
// The orientation turns a phone's landscape frames upright while it is held in portrait.
const capture = new Publish.Video.Capture({ source: video, orientation: camera.out.orientation });

const broadcast = new Publish.Broadcast({
    connection,
    enabled: true,
    name: Publish.Net.Path.from("alice.hang"),
    display: capture.out.display,
    rotation: capture.out.rotation,
});

// Video encodes while enabled. Audio buffers raw PCM until someone subscribes.
// Set `broadcast.onDemand` to "off" to encode both continuously.
new Publish.Video.Encoder("video/hd", { broadcast, capture, enabled: true });
new Publish.Video.Encoder("video/sd", { broadcast, capture, enabled: true, config: { maxScale: 0.25 } });
const audioSource = new Publish.Signals.Computed((effect) => effect.get(microphone.out.source)?.audio);
const audioCapture = new Publish.Audio.Capture({ source: audioSource });
new Publish.Audio.Encoder("audio", { broadcast, capture: audioCapture, enabled: true });
```

The encoders split the connection's send bandwidth estimate. To publish without a `connection`, pass an `origin` you serve yourself, with an optional `bandwidth` estimate.

`broadcast.out.error` is the broadcast's own failure or the first among its encoders, and `<moq-publish>` reports capture and encoder failures alike on `el.out.error`.

For a [custom preview](/lib/js/watch#custom-rendering), use `Publish.latestFrame(effect, capture.out.frames)`. Note that browser screen capture must be constructed inside a user gesture, and audio capture activates after the first page interaction.

## Voice turns

End a voice turn with `flush()`, which encodes everything captured so far, pads the last partial frame, and closes its group, so you never append silence to push out the last word. The track stays open for the next turn. Await it before muting, disabling, or closing the encoder, which drop audio still waiting to be encoded:

```ts
const voice = new Publish.Audio.Encoder("audio", { broadcast, capture: audioCapture });

// When the talker releases the button, or an agent's reply has been fully enqueued:
await voice.flush();
voice.muted.set(true);
```

With no subscriber, the turn is retained up to the broadcast's `maxAge` like any other audio, and `flush()` resolves without waiting for one.

## Alternate audio and captions

Attach multiple audio tracks with BCP-47 `lang` tags, or publish timed captions on `Publish.MediaClock.now()`:

```ts
const english = new Publish.Audio.Capture({ source: englishTrack });
const spanish = new Publish.Audio.Capture({ source: spanishTrack });
new Publish.Audio.Encoder("audio/en", { broadcast, capture: english, config: { lang: "en" } });
new Publish.Audio.Encoder("audio/es", { broadcast, capture: spanish, config: { lang: "es-419" } });
```

```ts
const captions = broadcast.text("captions/en");
captions.config.set({ format: "utf8", role: "caption", lang: "en", container: { kind: "legacy" } });
const cues = new Publish.Signals.Effect();
cues.run((effect) => {
    const track = effect.get(captions.track);
    if (!track) return;
    const legacy = Publish.Hang.Container.Legacy;
    const producer = new legacy.Producer(track, new legacy.Format("data"));
    producer.encode(new TextEncoder().encode("Welcome"), Publish.MediaClock.now(), true);
    producer.cut();
});
```

## Hosted assets

Host the package's assets on your origin when either applies:

- **Bundled apps** (Vite, Next.js, webpack, esbuild, Bun) that support browsers without native `AudioEncoder` or `AudioDecoder`. Bundlers leave the libav fallback's worker and WebAssembly files behind, so its audio fails to load.
- **Strict CSP** that disallows `blob:` in `script-src`/`worker-src`, which worklets and workers load from by default.

Copy `node_modules/@moq/publish/assets/*` to a static folder (re-copy on upgrades) and set the base URL before starting capture:

```ts
import * as Publish from "@moq/publish";

Publish.assets("/moq/");
```

For the libav fallback under a strict CSP, also allow `'wasm-unsafe-eval'` in `script-src`.

Even with hosted assets, the WebSocket fallback tries to start a `blob:` worker when the send buffer fills in a hidden tab. If CSP blocks it, socket activity and page timers still wake the sender, but a quiet upload can take longer.
