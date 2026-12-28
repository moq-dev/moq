<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

# @moq/publish

[![npm](https://img.shields.io/npm/v/@moq/publish)](https://www.npmjs.com/package/@moq/publish)
[![TypeScript](https://img.shields.io/badge/TypeScript-ready-blue.svg)](https://www.typescriptlang.org/)

Publish media to [Media over QUIC](https://moq.dev/) (MoQ) broadcasts, built on top of [@moq/hang](https://www.npmjs.com/package/@moq/hang) and [@moq/net](https://www.npmjs.com/package/@moq/net).

## Installation

```bash
bun add @moq/publish
# or
npm add @moq/publish
```

### No-build CDN usage

For quick demos or embeds where a bundler is overkill, esm.sh serves the
published npm package as a browser-ready ESM module. Bare imports like
`@moq/hang` are automatically rewritten to other esm.sh URLs. No build step or
import map required:

```html
<script type="module">
    import "https://esm.sh/@moq/publish/element";
    import "https://esm.sh/@moq/publish/ui";
</script>

<moq-publish-ui>
    <moq-publish url="https://relay.example.com/anon" name="room/alice.hang" source="camera">
        <video muted autoplay></video>
    </moq-publish>
</moq-publish-ui>
```

Pin a version range in the URL for production, e.g.
`https://esm.sh/@moq/publish@0.22/element`. jsDelivr's `+esm` endpoint
(`https://cdn.jsdelivr.net/npm/@moq/publish/element.js/+esm`) works the same way
if you prefer it.

For anything beyond embedding on a static page you should install the
package and use a real bundler (the examples below).

## Web Component

The simplest way to publish a stream:

```html
<script type="module">
    import "@moq/publish/element";
</script>

<moq-publish url="https://relay.example.com/anon" name="room/alice.hang" source="camera">
    <video muted autoplay></video>
</moq-publish>
```

### Attributes

| Attribute   | Type    | Default  | Description                     |
|-------------|---------|----------|---------------------------------|
| `url`       | string  | required | Relay server URL                |
| `name`      | string  | required | Broadcast name                  |
| `versions`  | string  | stable versions | Comma-separated protocol versions to offer, most preferred first, like `moq-transport-18,moq-lite-06` |
| `source`    | string  | -        | `"camera"`, `"screen"`, `"file"` |
| `muted`     | boolean | false    | Stop publishing audio |
| `visible`   | string  | `"always"` | `"never"` stops publishing video; the same keywords as `<moq-watch visible>` |
| `idle`      | string  | `"hold"` | What a muted or hidden track does with its device: `"hold"` keeps it open so resuming is instant, `"release"` closes it so the browser's capture indicator goes dark. A screen share or file stops once both are off. |
| `preview`   | string  | `"source"` | Show the captured video (`"source"`) or hide the preview (`"none"`) |
| `backend`   | string  | `"auto"` | Graphics API for a `<canvas>` preview: `"auto"`, `"webgpu"`, `"2d"` |
| `announce`  | string  | `"source"` | When to advertise: `"always"` or `"source"` (once media is captured). A camera source waits for every enabled track, and `"source"` waits until each captured track's config resolves or fails, so the first catalog lists every rendition. After its first announcement, a camera stays announced until deselected or disconnected, including mute, hide, device swaps, and capture retries. The broadcast is created while connected either way. To keep it out of discovery, use a hidden name with a `.`-prefixed segment; it is still subscribable by name. |
| `stats`     | boolean | false    | Publish a `stats.json` track, named in the catalog, reporting what each rendition sent and the PROBE round-trip time |
| `echo-path` | string  | -        | Solicit viewer feedback under this path, relative to the broadcast (from `room/live`, `viewers` is `room/viewers`). Deprecated: 0.23.0 replaces it with `feedback-path`. |

Property and built-in UI changes reflect into attributes. Invalid URLs, version lists, and
source/preview/backend/announce modes are refused: their property setters throw, and malformed markup
reports a browser `error` event and suspends media until corrected or removed. Defaults apply
when attributes are absent.

A nested `<video>` shows the raw capture; a `<canvas>` is drawn by the element.
Capture failures are observable through `el.sources.video`, `el.sources.audio`,
and `el.sources.file`. Every source reports its phase in `out.state`: `off`,
`prompting`, `live` with its media, or `ended` with a reason (`dismissed` when
permission is refused or a picker dismissed, `stopped` when a screen share ends, or `error` with the `Error`). A refused camera or microphone capture waits for a permission, device, settings, or enabled state change.
Call `retry()` on an enabled camera or microphone to retry immediately without interrupting a live track.

If camera startup ends in an error with video enabled, the element releases the
microphone and clears `source`. Subscribe to the camera's `out.state` to see the
error before the element clears `el.sources.video`. `<moq-publish-ui>` shows the
error in the source picker, where you can retry or choose another source.
Permission denials and microphone failures appear in the status badge. Once the
camera broadcast goes live, losing the camera keeps the source selected for
recovery and the badge reports any failure.

The badge reads `LIVE` (or `VIDEO ONLY` / `AUDIO ONLY` with a track off) only while a viewer could play
every enabled track. Otherwise it names what is missing, such as `NAME NOT ALLOWED` when the session's
grant does not cover the broadcast, `VIDEO FAILED` when no codec works, or `CLICK TO ENABLE AUDIO` when
the browser holds audio for a gesture, and it recovers once that clears.

## JavaScript API

For more control, `Broadcast` owns the network broadcast and the catalog. Renditions are
registered by the encoders themselves, one per track name, so simulcast is just
more encoders:

Standalone components start enabled when `enabled` is omitted. Camera and microphone sources may
request permission immediately. Create an enabled screen source during the user gesture that
authorizes screen capture, or pass a live input that is false until that gesture. Audio capture
that starts before the page's first click or keypress waits for one: browsers suspend Web Audio
until then, and the audio rendition stays out of the catalog until samples flow.

```typescript
import * as Publish from "@moq/publish";

const connection = new Publish.Net.Connection({
    url: new URL("https://relay.example.com/anon"),
    enabled: true,
});

// Capture, then encode. The orientation turns a phone's landscape frames upright
// while it is held in portrait.
const camera = new Publish.Source.Camera({ enabled: true });
const video = new Publish.Signals.Computed((effect) => effect.get(camera.out.source)?.video);
const capture = new Publish.Video.Capture({ source: video, orientation: camera.out.orientation });

const broadcast = new Publish.Broadcast({
    connection,
    enabled: true,
    name: Publish.Net.Path.from("room/alice.hang"),
    display: capture.out.display,
    rotation: capture.out.rotation,
});

// Each encoder registers its rendition on the broadcast and encodes while enabled,
// subscribed or not, so a late viewer can reach back into the cache. Pass
// `onDemand: "all"` to the broadcast to encode only while someone is subscribed.

const hd = new Publish.Video.Encoder("video/hd", { broadcast, capture, enabled: true });
const sd = new Publish.Video.Encoder("video/sd", { broadcast, capture, enabled: true, config: { maxScale: 0.25 } });

// Tune an encoder at any time; undefined fields are auto-sized.
hd.config.set({ codec: "vp09.00.10.08", maxBitrate: 4_000_000 });

const microphone = new Publish.Source.Microphone({ enabled: true });
const audioSource = new Publish.Signals.Computed((effect) => effect.get(microphone.out.source)?.audio);
const audioCapture = new Publish.Audio.Capture({ source: audioSource });
const audio = new Publish.Audio.Encoder("audio", { broadcast, capture: audioCapture, enabled: true });
audio.volume.set(0.8);
audio.config.set({ codec: { mime: "opus", bitrate: 64_000 } });
```

Publish to either a `connection`, which also splits its send bandwidth estimate between the encoders and
supplies the statistics the `stats` track reports, or an `origin` you serve yourself, with optional
`bandwidth`, `probe`, and `sample`. Settings such as `broadcast.enabled`, `broadcast.name`, and
`broadcast.onDemand` are writable signals, seeded by the matching prop. Pass a `Signal` to share your own; the
broadcast never closes it.

An encoder that fails sets `out.error` and stops until its capture or settings change; call
`hd.retry()` or `audio.retry()` to restart it with the same ones. For audio, this also rebuilds a
capture that failed to start. `broadcast.out.error` is the broadcast's own failure or the first among its encoders, and
`<moq-publish>` reports capture and encoder failures alike on its own `out.error`.

Video encoders prefer hardware encoding, including on Firefox 143 and newer. AV1 is only
considered with hardware acceleration; software selection starts with H.264.
Screen capture passes `{ track, get scale() { ... } }` as its video source, reading
the current `screenPixelRatio` for each captured frame. Custom sources can use a
fixed `scale: 2` or a live property getter.
Encoders default to logical resolution when the browser supplies
`screenPixelRatio` and native dimensions: a 5120×2880 surface at 2× encodes at
2560×1440. Browsers without that metadata keep the captured resolution.
Explicit `maxPixels`, `maxScale`, or source width/height limits override this
default; `maxScale: 1` preserves the captured resolution.

Serve application tracks alongside the media with `broadcast.out.active`, the
underlying producer, and advertise them with `broadcast.catalog.mutate(...)`.

## UI Web Component

`@moq/publish` includes a Web Component UI overlay (`<moq-publish-ui>`) with source selection (camera, screen, file, microphone), audio/video toggles, a status badge, fullscreen, and a stats panel. It is built on top of `@moq/signals` with no framework dependency.

```html
<script type="module">
    import "@moq/publish/element";
    import "@moq/publish/ui";
</script>

<moq-publish-ui>
    <moq-publish url="https://relay.example.com/anon" name="room/alice.hang" source="camera">
        <video muted autoplay></video>
    </moq-publish>
</moq-publish-ui>
```

The `<moq-publish-ui>` element automatically discovers the nested `<moq-publish>` element and wires up reactive controls.

The player's corners are rounded by default. Set `border-radius` on the element to change them, such as `moq-publish-ui { border-radius: 0; }`. Fullscreen is always square.

## Features

- **Camera & microphone**: Capture from user devices
- **Screen sharing**: Capture display or window
- **File playback**: Publish from a media file
- **WebCodecs encoding**: Hardware-accelerated video and audio encoding
- **Reactive state**: All properties are signals from `@moq/signals`
- **Simulcast**: Any number of renditions, each its own encoder and track
- **Custom tracks**: Application tracks and catalog sections ride alongside the media

## License

Licensed under either:

- Apache License, Version 2.0 ([LICENSE-APACHE](https://github.com/moq-dev/moq/blob/main/LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT) or http://opensource.org/licenses/MIT)
