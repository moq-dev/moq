# Migrating @moq/publish

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### Boolean attributes fail closed

Boolean attributes now accept only bare presence, the attribute name, `true`, `1`, `false`, or `0`, with whitespace and case ignored. Values such as `"yes"`, `"no"`, `"on"`, `"off"`, and misspellings now suspend `<moq-publish>` until corrected or removed. Update generated markup to use a supported value, for example `muted="true"` or `stats="false"`.

## 0.5 -> 0.22

### `invisible` is `visible="never"` ([#10716](https://github.com/moq-dev/moq/pull/10716))

`<moq-publish invisible>` is `<moq-publish visible="never">`, using `<moq-watch visible>`'s keywords, and the `el.invisible` boolean is `el.visible: "always" | "never"` (default `"always"`): `el.invisible = true` becomes `el.visible = "never"`.
A leftover `invisible` attribute suspends the element with an error naming the replacement, and assigning `el.invisible` throws after hiding video, so a page that meant to publish audio only never sends its camera.

### `<moq-publish>` controls nest by media kind, and the element has `close()` ([#10716](https://github.com/moq-dev/moq/pull/10716))

Move the per-media controls under `video` and `audio`, like `<moq-watch>`'s:

| Before | After |
| --- | --- |
| `controls.muted` | `controls.audio.muted` |
| `controls.invisible` | `controls.video.visible` (`"always"` or `"never"`) |
| `controls.preview` | `controls.video.preview` |

`source`, `announce`, `stats`, `echoPath`, and `idle` stay at the top level, as do the element's attributes and their properties (`el.muted`, `el.preview`, ...).
Discard an element with `el.close()` instead of `el.signals.close()`; `signals` remains for subscriptions.

### `muted` and hidden video keep capture open ([#7157](https://github.com/moq-dev/moq/pull/7157), [#8945](https://github.com/moq-dev/moq/pull/8945))

`<moq-publish muted>` and `visible="never"` now stop only the encoder, so the microphone and camera stay open and the browser's capture indicators stay lit.
Unmuting no longer waits on getUserMedia, a new AudioContext, or a camera reopen.
A camera source opens both devices even when it starts muted or hidden.
To release each device while it is muted or hidden, as before, set `idle="release"`.

### Muting suppresses audio instead of disabling the rendition ([#7942](https://github.com/moq-dev/moq/pull/7942))

`<moq-publish muted>` no longer marks the audio rendition `enabled: false`: it sends nothing, the rendition stays enabled in the catalog, and listeners stay subscribed, so the next word reaches them at once.
Each muted span ends with a discontinuity marker, which players treat as intentional silence.
The same is available on `Audio.Encoder` as the new `muted` knob; keep `enabled: false` for a stop the rendition does not come back from soon.
A viewer that read `enabled: false` in the catalog as "muted" no longer sees one; publish that state in your own catalog section or data track.

### Element reflection and invalid configuration ([#6904](https://github.com/moq-dev/moq/pull/6904))

Property and built-in UI changes now reflect into attributes. Invalid source/preview/backend/announce modes, URLs, and version lists throw instead of selecting defaults; remove an attribute to use its default.
Catch those property setter errors. A browser reports malformed markup through its normal `error` event, and the element suspends media until those invalid attributes are corrected or removed. A valid property assignment also corrects that attribute. An empty, duplicate, or unsupported `versions` list now throws from the setter instead of failing on `el.connection.error`; check a list up front with `Net.Connection.checkVersions`.
A `File` source reflects as `source="file"` while retaining the selected `File`; reflection does not reopen the picker or replace it with a source selector.

### `announce="never"` is gone ([#6761](https://github.com/moq-dev/moq/pull/6761), [#8262](https://github.com/moq-dev/moq/pull/8262))

A broadcast that is never announced has no route at the relay, so nobody could subscribe to it.
Use `announce="always"` or `"source"`, and give a broadcast that should stay unlisted a hidden name with a `.`-prefixed segment, such as `room/.me`: discovery leaves it out, but it is still subscribable by name.
An element still set to `never`, or any other invalid value, throws from the property setter, and an invalid attribute suspends the element until it is corrected or removed. `announce` is `"always" | "source"`.

### Camera and microphone report `out.state` ([#10716](https://github.com/moq-dev/moq/pull/10716))

`Source.Camera.out.error` and `Source.Microphone.out.error` are gone. Every source (`Camera`, `Microphone`, `File`, and `Screen`) reports `out.state`, a `Source.State`: `off`, `prompting`, `live` with its `media`, or `ended` with a `Source.End` reason.
Check `state.kind === "ended"`, then `state.reason`: `"dismissed"` when permission is refused, `"error"` with `state.error`, or `"stopped"` when a screen share ends on its own. `out.source` still holds the media.

```ts
const state = camera.out.state.peek();
if (state.kind === "ended" && state.reason === "error") console.error(state.error);
```

### `Audio.Encoder` takes one `config`, and encoders take a `join` ([#8121](https://github.com/moq-dev/moq/pull/8121), [#10716](https://github.com/moq-dev/moq/pull/10716))

`Audio.Encoder`'s `codec` and `groupDuration` props and signals are one `config: Signal<Audio.Config | undefined>` holding `{ codec, join }`, matching `Video.Encoder.config`; `volume` and `muted` stay separate signals.
`new Audio.Encoder(name, { codec, groupDuration: 100 })` is `new Audio.Encoder(name, { config: { codec, join: Clock.Duration.millis(100) } })`, and `encoder.codec.set(codec)` is `encoder.config.update((config) => ({ ...config, codec }))`, which keeps `join`.
`Video.Config.keyframeInterval` is `join`: `{ keyframeInterval: 2000 }` is `{ join: Clock.Duration.millis(2000) }`.
A zero `join` used to keyframe every video frame or put every audio frame in its own group; it now refuses the rendition. Pass a positive duration shorter than a frame for one group per frame.

### `Audio.Kind` drops `"auto"` ([#9000](https://github.com/moq-dev/moq/pull/9000))

`Audio.Kind` is `"voice" | "music"`, and `Audio.SourceConfig.kind` and `Audio.SampleSource.kind` are optional. Drop `kind: "auto"`, or pass a bare track.

### `OpusConfig.usedtx` is removed

Opus DTX is always off, since Chromium's DTX output shifts the audio timeline.
Remove the field; a plain-JS caller still passing it is ignored.

### AAC encoding support is a `Level` ([#6481](https://github.com/moq-dev/moq/pull/6481))

`Support.Audio.aac` is `"full" | "none"` like `opus`, instead of a boolean.
Replace `aac === true` with `aac === "full"`.

### Video tracks advertise refresh

Every `Broadcast.video()` track now advertises a refresh ratio of 2, so a producer registered there must open a group with a keyframe whenever `track.demand().wanted` passes the largest group.
The bundled `Encoder` already does; a custom producer has to as well.

### The capture graph renders to no output device ([#7881](https://github.com/moq-dev/moq/pull/7881))

`Audio.Capture`'s and `Audio.Encoder`'s `root` now sit in an `AudioContext` built with `sinkId: { type: "none" }`, which shortens the bursts capture hands the encoder.
Tapping `root` for analysis works as before, but where the browser supports `sinkId`, anything connected to that context's `destination` is no longer heard.
To monitor the microphone, play the track through a context of your own.

### `Broadcast.net` is `Broadcast.out.active` ([#6481](https://github.com/moq-dev/moq/pull/6481), [#9921](https://github.com/moq-dev/moq/pull/9921))

`Broadcast.net` is `Broadcast.out.active`, a read-only `Getter`, and the group duration the catalog declares is `Broadcast.out.join`. `effect.get(broadcast.net)` becomes `effect.get(broadcast.out.active)`; the broadcast alone replaces the producer.

### Durations and times are `Clock` types ([#6481](https://github.com/moq-dev/moq/pull/6481), [#8295](https://github.com/moq-dev/moq/pull/8295))

`Net.Time.Milli`, `Net.Time.Micro`, and the other number units are gone. Durations are `Duration` and instants `Instant` from `@moq/clock`, which `@moq/publish` re-exports as `Clock`: pass `Clock.Duration.millis(n)` where you passed `n` milliseconds, and read `.asMillis()`. This covers `maxAge`, the encoders' `join` and `frameDuration`, and `Audio.AudioFrame.timestamp`.

### `maxAge` is a `Duration`, and `null` is unlimited ([#7729](https://github.com/moq-dev/moq/pull/7729), [#8295](https://github.com/moq-dev/moq/pull/8295))

`Broadcast`'s `maxAge` input takes a `Clock.Duration` instead of milliseconds (`Clock.Duration.millis(n)`), or `null` for no publisher limit on its media tracks; omitted is still 30 seconds (`Container.MAX_AGE` from `@moq/hang`). With `null`, on-demand audio keeps 30 seconds of raw PCM, since raw history needs a finite bound.
Tracks an application creates on `broadcast.out.active` follow `@moq/net` and default to a zero max age; pass `maxAge: null` (or a window) where readers reach back for history.

### The catalog declares `sync.interval` and moves `clock` to `sync.clock` ([#7652](https://github.com/moq-dev/moq/pull/7652), [#8977](https://github.com/moq-dev/moq/pull/8977))

`Broadcast.catalog` advertises the page's wall-clock mapping as `sync.clock` instead of the root `clock`; read `catalog.sync?.clock` in a `mutate` callback.
When the catalog first lists a video or audio rendition, the broadcast also declares the longest group among its renditions as `sync.interval`, which an HLS or DASH export cuts its segments on.
The video encoder offers its `join` (2 seconds by default) and the audio encoder its `join` (100 ms by default).
A custom producer that wants its rendition exported sets `rendition.join` to its longest group before its config lists it.

### The catalog has no compressed copy ([#7046](https://github.com/moq-dev/moq/pull/7046))

A broadcast publishes only `catalog.json`, which `@moq/net` compresses on the wire; `catalog.json.z` and `Broadcast.CATALOG_TRACK_COMPRESSED` are gone. Readers from this release subscribe to `catalog.json`.

### A disabled rendition stays in the catalog ([#4915](https://github.com/moq-dev/moq/pull/4915))

`enabled: false` keeps the rendition in the catalog with `enabled: false` instead of removing it, and viewers skip it.
Code that read a missing rendition as disabled should check `catalog.video?.renditions[name]?.enabled === false`.

### Tracks persist for the broadcast's life ([#5068](https://github.com/moq-dev/moq/pull/5068))

`Rendition.close()` no longer closes the network track.
A `maxAge` change, or replacing a closed rendition track, recreates `broadcast.out.active`, and registering a name under a different kind on the same network broadcast throws.

### Outputs are read-only, knobs are `readonly`, and internals are private ([#8088](https://github.com/moq-dev/moq/pull/8088), [#8296](https://github.com/moq-dev/moq/pull/8296), [#9921](https://github.com/moq-dev/moq/pull/9921))

- Every exported `*Output` type (`Audio.{Capture,Encoder}Output`, `Video.{Capture,Encoder}Output`, `Source.{Camera,Device,File,Microphone,Screen}Output`) declares `Getter` fields instead of `Signal`. Reads are unchanged; stop writing through them.
- Knob fields are `readonly` (still `.set()`-able, no longer replaceable): `Audio.Capture.{sampleRate, channelCount}`, `Audio.Encoder.{volume, config}`, `Video.Encoder.config`, `Source.{Camera, Microphone}.constraints`, `Source.Screen.{video, audio}`, `Source.File.file`, `Source.Device.preferred`. On `<moq-publish>`, `audio`, `video`, `broadcast`, and `connection` are `readonly`.
- `CatalogProducer` is a type with only `mutate`; `serve()` and `Source.Device.capture()` are private. A hand-served catalog writes a `Json.Snapshot.Producer` of `Catalog.encode(...)`.
- `Preview.Transcode` and its `Transcode*` types are gone.
- `Audio.isSampleSource`, `Audio.normalizeSource`, `Audio.sourceKind`, `Video.isStreamTrack`, and `Video.normalizeSource` are gone: inline the one-line checks.

### Rendition stats use hang's types ([#8263](https://github.com/moq-dev/moq/pull/8263))

`Video.Stats` and `Audio.Stats` are type aliases derived from `@moq/hang`'s `Stats.RenditionInput`, with the same fields. Code that only reads them needs no change.

## 0.4 -> 0.5

### Publish takes an origin

Pass `origin: connection.origin` to `Publish.Broadcast` instead of a `connection` signal.
