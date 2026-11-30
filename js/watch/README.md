<p align="center">
	<img height="128px" src="https://github.com/moq-dev/moq/blob/main/.github/logo.svg" alt="Media over QUIC">
</p>

# @moq/watch

[![npm](https://img.shields.io/npm/v/@moq/watch)](https://www.npmjs.com/package/@moq/watch)
[![TypeScript](https://img.shields.io/badge/TypeScript-ready-blue.svg)](https://www.typescriptlang.org/)

Subscribe to and render [Media over QUIC](https://moq.dev/) (MoQ) broadcasts, built on top of [@moq/hang](../hang) and [@moq/net](../net).

## Installation

```bash
bun add @moq/watch
# or
npm add @moq/watch
```

### No-build CDN usage

For quick demos or embeds where a bundler is overkill, esm.sh serves the
published npm package as a browser-ready ESM module. Bare imports like
`@moq/hang` are automatically rewritten to other esm.sh URLs. No build step or
import map required:

```html
<script type="module">
    import "https://esm.sh/@moq/watch/element";
    import "https://esm.sh/@moq/watch/ui";
</script>

<moq-watch-ui>
    <moq-watch url="https://relay.example.com/anon" name="room/alice.hang">
        <canvas></canvas>
    </moq-watch>
</moq-watch-ui>
```

Pin a version range in the URL for production, e.g.
`https://esm.sh/@moq/watch@0.6/element`. jsDelivr's `+esm` endpoint
(`https://cdn.jsdelivr.net/npm/@moq/watch/element.js/+esm`) works the same way
if you prefer it.

For anything beyond embedding on a static page you should install the
package and use a real bundler (the examples below).

## Web Component

The simplest way to watch a stream:

```html
<script type="module">
    import "@moq/watch/element";
</script>

<moq-watch url="https://relay.example.com/anon" name="room/alice.hang">
    <canvas></canvas>
</moq-watch>
```

### Attributes

| Attribute        | Type                       | Default       | Description                              |
|------------------|----------------------------|---------------|------------------------------------------|
| `url`            | string                     | required      | Relay server URL                         |
| `name`           | string                     | required      | Broadcast name/path                      |
| `versions`       | comma-separated list       | stable versions | Protocol versions to offer, most preferred first, like `moq-transport-18,moq-lite-06` |
| `paused`         | boolean                    | false         | Pause playback                           |
| `muted`          | boolean                    | false         | Mute audio without changing volume       |
| `visible`        | never, distance, or always | `20%`         | When to download video (see below)       |
| `volume`         | number                     | 0.5           | Audio level (0-1), independent of mute    |
| `backend`        | auto, webgpu, 2d           | `auto`        | Graphics API for the canvas. `auto` picks WebGPU where it can render video, else Canvas2D. |
| `video-priority` | integer, -128 to 127       | 60            | Delivery priority of the video track, higher sent first. It ranks against every subscription on the connection, so elements sharing a `url` can favor one video over another under congestion. Above every element's `audio-priority` (80 by default), video is sent ahead of audio. |
| `audio-priority` | integer, -128 to 127       | 80            | Delivery priority of the audio track, ranked as `video-priority` is. |
| `follow`         | boolean                    | true          | Follow the broadcast's announcements: wait for one before subscribing, and move to each restart. Ignored when the relay does not support broadcast discovery. |
| `delay`          | `auto`, duration, `instant` | `auto`       | Distance from the live edge. `instant` paints frames as they decode and disables audio. |
| `lookahead`      | duration                   | `0ms`         | How far future-dated media may run ahead of the live edge. Not a jitter buffer: live streams tune `delay`. |
| `stretch`        | duration                   | `200ms`       | How far audio may trail the clock after a stall before it skips onto it. `0` turns the time stretch off, so received audio plays unaltered. |
| `captions`       | string                     | off           | Text rendition to render. |
| `catalog-format` | hang, msf, manual          | auto-detected | The catalog format; detected from the name suffix unless set. |
| `echo`           | path segment               | -             | The viewer's feedback name: once the catalog solicits feedback, publish `<echo path>/<name>.echo` reporting what each rendition received and played. |

Property and built-in UI changes reflect into attributes. Invalid URLs, numbers, durations,
version lists, echo names, and rendering/catalog modes are refused: their property setters throw, and malformed markup
reports a browser `error` event and suspends media until corrected or removed. Defaults apply
when attributes are absent.

The `visible` attribute controls when the video track is downloaded, based on the canvas
position relative to the viewport:

- `never`: never download video.
- a distance (`0px`, `200px`, `100%`, ...): download while the canvas is within that distance
  of the viewport **and** the tab is visible. `0px` means strictly on screen; a larger distance
  (`20%`, the default) pre-warms the video before it scrolls into view.
- `always`: always download video, regardless of the canvas position or tab visibility.

Only the distance mode suspends video while the tab is hidden; `always` keeps downloading.

### Playing in step

Wrap several `<moq-watch>` in a `<moq-sync>` to show the same capture instant in each, aligned
through every broadcast's catalog `sync.clock`. It takes `delay` (`auto` or a duration, default
`auto`) and `cap` (a duration, default `10s`); a member that can't stay in step within the cap,
or plays media without a `sync.clock`, plays alone and carries an `out-of-sync` attribute. A member with
`delay="instant"` or a `lookahead` plays alone and reports a browser `error` event, as invalid markup does. Page CSS on
`<moq-sync>` overrides its default `display: contents`, as to make it the grid. A camera clock that is off stays in step while the group's
playhead falls within that member's reach, from its own target to the cap: one ahead shows images
that much older, one behind holds the whole group back; between two members that can't play
together, the one already in step keeps its place, and otherwise the one linked first (in static markup, the first in document order). In JavaScript, pass one shared `Sync` as each `Player`'s `sync`.

## JavaScript API

For a headless player, construct `Player` with a connection origin and a canvas.
It owns the broadcast, rendition selection, synchronized decoders, video
renderer, audio emitter, and captions. Pass `Signal` values to change controls
later; call `close()` when playback ends.

```typescript
import * as Watch from "@moq/watch";
import { Signal } from "@moq/signals";

const connection = new Watch.Net.Connection({
    url: new URL("https://relay.example.com/anon"),
    enabled: true,
});
const muted = new Signal(false);
const player = new Watch.Player({
    origin: connection.origin,
    probe: connection.probe,
    name: Watch.Net.Path.from("room/alice.hang"),
    video: { canvas },
    audio: { muted },
});

// player.broadcast, player.video, player.audio, player.text,
// player.renderer, player.emitter, and player.sync expose the pipeline.
// Later: player.close(); connection.close();
```

Per-media inputs nest by kind: `video` takes `target`, `canvas`, `visible`,
`backend`, and `priority`; `audio` takes `target`, `volume`, `muted`, and
`priority`; `text` takes the caption `target` and its `container`. A `target` pins a rendition by catalog
name or, for video, caps its size and bitrate. `<moq-watch>` exposes the same
signals under `controls.video`, `controls.audio`, and `controls.text`.

`<moq-watch>` wraps this same `Player` and maps attributes to its controls.
`Broadcast`, `Sync`, and the `Video`, `Audio`, and `Text` components remain
available when an application needs a different pipeline.

## UI Web Component

`@moq/watch` includes a Web Component UI overlay (`<moq-watch-ui>`) with playback controls, volume, buffering indicator, unsupported catalog and codec notices, quality selector, and stats panel. It is built on top of `@moq/signals` with no framework dependency.

```html
<script type="module">
    import "@moq/watch/element";
    import "@moq/watch/ui";
</script>

<moq-watch-ui>
    <moq-watch url="https://relay.example.com/anon" name="room/alice.hang">
        <canvas></canvas>
    </moq-watch>
</moq-watch-ui>
```

The `<moq-watch-ui>` element automatically discovers the nested `<moq-watch>` element and wires up reactive controls.

## Features

- **WebCodecs decoding**: Hardware-accelerated video and audio decoding
- **Reactive state**: All properties are signals from `@moq/signals`
- **Latency control**: A delay target plus optional buffering for future-dated frames
- **Synchronized walls**: `<moq-sync>` plays sibling broadcasts on one wall-clock timeline
- **Quality selection**: Switch between available renditions
- **Custom tracks**: Unknown catalog sections pass through, and `broadcast.out.active` subscribes your own tracks

## License

Licensed under either:

- Apache License, Version 2.0 ([LICENSE-APACHE](../../LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](../../LICENSE-MIT) or http://opensource.org/licenses/MIT)
