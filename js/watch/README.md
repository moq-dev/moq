<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

# @moq/watch

[![npm](https://img.shields.io/npm/v/@moq/watch)](https://www.npmjs.com/package/@moq/watch)
[![TypeScript](https://img.shields.io/badge/TypeScript-ready-blue.svg)](https://www.typescriptlang.org/)

Subscribe to and render [Media over QUIC](https://moq.dev/) (MoQ) broadcasts, built on top of [@moq/hang](https://www.npmjs.com/package/@moq/hang) and [@moq/net](https://www.npmjs.com/package/@moq/net).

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
`https://esm.sh/@moq/watch@0.22/element`. jsDelivr's `+esm` endpoint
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
| `mode`           | `live`, `dvr`              | `live`        | Join live or start at the oldest retained media on timed tracks. |
| `archive`        | string                     | -             | Name of a broadcast holding this one's history past its max age, for `seek` in DVR mode. |
| `speed`          | positive finite number     | `1`           | Playback rate in DVR mode (audio plays only at `1`). |
| `paused`         | boolean                    | false         | Pause playback                           |
| `muted`          | boolean                    | false         | Mute audio without changing volume       |
| `visible`        | never, distance, or always | `20%`         | When to download video (see below)       |
| `volume`         | number                     | 0.5           | Audio level (0-1), independent of mute    |
| `backend`        | auto, webgpu, 2d           | `auto`        | Graphics API for the canvas. `auto` picks WebGPU where it can render video, else Canvas2D. |
| `video-priority` | integer, -128 to 127       | 60            | Delivery priority of the video track, higher sent first. It ranks against every subscription on the connection, so elements sharing a `url` can favor one video over another under congestion. Above every element's `audio-priority` (80 by default), video is sent ahead of audio. |
| `audio-priority` | integer, -128 to 127       | 80            | Delivery priority of the audio track, ranked as `video-priority` is. |
| `follow`         | boolean                    | true          | Follow the broadcast's announcements: wait for one before subscribing, and move to each restart. Ignored when the relay does not support broadcast discovery. |
| `delay`          | `auto`, duration, `instant` | `auto`       | Distance from the live edge (`{ min, max }` in JS). `instant` paints frames as they decode and disables audio. |
| `delay-min`      | duration                   | -             | Minimum automatic delay bound (with `delay="auto"`, up to `10s`). |
| `delay-max`      | duration                   | -             | Maximum automatic delay bound (with `delay="auto"`, up to `10s`). |
| `lookahead`      | duration                   | `0ms`         | How far future-dated media may run ahead of the live edge. Not a jitter buffer: live streams tune `delay`. |
| `stretch`        | duration                   | `200ms`       | How far audio may trail the clock after a stall before it skips onto it. `0` turns the time stretch off, so received audio plays unaltered. |
| `captions`       | string                     | off           | Text rendition to render. |
| `catalog-format` | hang, msf, manual          | auto-detected | The catalog format; detected from the name suffix unless set. |
| `echo`           | path segment               | -             | The viewer's feedback name: once the catalog solicits feedback, publish `<echo path>/<name>.echo` reporting what each rendition received and played. Deprecated: 0.23.0 replaces it with `feedback`. |
| `out-of-sync`    | boolean, set by the player | -             | Present while the player sits in a `<moq-sync>` but plays alone, out of step with it (see Playing in step). Read-only: the page styles it. |

Set `mode="dvr"` on the element or pass `mode: "dvr"` to `Player` for a recording.
Playback starts at the retained opening even when earlier groups have been pruned.
The player reads ahead by `delay` plus `lookahead` (one second of lookahead when unset or zero).
Pausing holds that position. A growing recording can keep appending until the publisher finishes it.
In DVR mode, `seek(timestamp)` on the element or `Player` jumps to a media time: playback resumes at
`timestamp`, or at the next group when it falls in a gap or before the oldest retained one. The catalog
in effect at that time picks the renditions, so a recording whose ingest sessions renamed tracks still
plays across them. Set `mode` back to `live` to rejoin the live edge: `el.mode = "live"` on the element, or
`player.controls.mode.set("live")` on a `Player`.

To rewind past what the live broadcast's cache keeps, name an [archive](https://doc.moq.dev/concept/archives)
of it with the `archive` attribute or `Player` input:

```typescript
import * as Watch from "@moq/watch";

const connection = new Watch.Net.Connection({ url: new URL("https://relay.example.com/anon"), enabled: true });
const player = new Watch.Player({
    connection,
    name: Watch.Net.Path.from("room/alice.hang"),
    archive: Watch.Net.Path.from("archive/alice"),
});

player.controls.mode.set("dvr");
player.seek(Watch.Clock.wall().sub(Watch.Clock.Duration.secs(3600))); // an hour ago
player.controls.mode.set("live"); // back to the live edge
```

A seek within the live track's max age plays from the live broadcast, and an older one from the archive.
`seek` takes a media time on the timeline `sync.now()` reports, or a `Clock.Wall`, which needs the catalog's
`sync.clock`. That clock also lines up an archive with a timeline of its own; without one on both, they are
taken to share a timeline. Playback moves on to the live broadcast when the archive ends. `out.broadcast`
is the broadcast being played, and `player.broadcast` always the live one.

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
`auto`) and `cap` (a duration, default `10s`). A member that can't stay in step within the cap, or
plays media without a `sync.clock`, plays alone and carries an `out-of-sync` attribute. In
JavaScript, pass one `Timeline` as each `Player`'s `timeline`, and read `player.sync.out.timeline`. See the
[guide](https://doc.moq.dev/lib/js/watch#playing-in-step) for clock errors, refusals, and styling.

## JavaScript API

For a headless player, construct `Player` with a connection and a canvas.
It owns the broadcast, rendition selection, synchronized decoders, video
renderer, audio emitter, and captions. Change settings later through
`player.controls`; call `close()` when playback ends.

```typescript
import * as Watch from "@moq/watch";

const connection = new Watch.Net.Connection({
    url: new URL("https://relay.example.com/anon"),
    enabled: true,
});
const player = new Watch.Player({
    connection,
    name: Watch.Net.Path.from("room/alice.hang"),
    video: { canvas },
});
player.controls.audio.muted.set(true);

// player.broadcast, player.video, player.audio, player.text,
// player.renderer, player.emitter, and player.sync expose the pipeline.
// Later: player.close(); connection.close();
```

Play from exactly one source:

- `connection`: a `Connection`. Its players share the receive bandwidth estimate, and the player reads its
  transport statistics.
- `origin`: an `Origin` you read from yourself. Pass `viewers` to share an estimate between players on it.
- `broadcast`: a `Broadcast.Consumer` you already hold, which takes no `name`, `follow`, or `archive`. The player
  never closes it.

Each may be a `Signal` and may start `undefined`, so a player can be built before there is anything to play.

Every setting is a writable signal on `player.controls`, seeded by the matching prop. Pass a value, or a
`Signal` of your own to share it: two players given one `muted` signal mute together, and closing a player
leaves your signal alone. A read-only `Computed` or `Derived` is refused with a `TypeError`, so mirror it with
an `Effect` that sets the control.

Per-media settings nest by kind: `video` holds `target`, `canvas`, `visible`,
`backend`, and `priority`; `audio` holds `target`, `volume`, `muted`, `pan`, and
`priority`; `text` holds the caption `target` and its `container`; `viewer` holds
`max` (optional bandwidth claim ceiling for allocation and automatic rendition
selection; a pinned rendition can exceed it). A `target` pins a rendition by catalog
name or, for video, caps its size and bitrate. `pan` places the audio between the left (`-1`) and right (`1`)
speakers. `<moq-watch>` exposes the same signals under its own `controls`.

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

The player's corners are rounded by default. Set `border-radius` on the element to change them, such as `moq-watch-ui { border-radius: 0; }`. Fullscreen is always square.

## Features

- **WebCodecs decoding**: Hardware-accelerated video and audio decoding
- **Reactive state**: All properties are signals from `@moq/signals`
- **Latency control**: A delay target plus optional buffering for future-dated frames
- **Synchronized walls**: `<moq-sync>` plays sibling broadcasts on one wall-clock timeline
- **Quality selection**: Switch between available renditions
- **Custom tracks**: Unknown catalog sections pass through, and `broadcast.out.active` subscribes your own tracks

## License

Licensed under either:

- Apache License, Version 2.0 ([LICENSE-APACHE](https://github.com/moq-dev/moq/blob/main/LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT) or http://opensource.org/licenses/MIT)
