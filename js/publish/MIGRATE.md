# Migrating @moq/publish

How to update your code for each breaking change, newest first.

## Unreleased

### Muting suppresses audio instead of disabling the rendition ([#7942](https://github.com/moq-dev/moq/pull/7942))

`<moq-publish muted>` no longer marks the audio rendition `enabled: false`: it sends nothing, the rendition stays enabled in the catalog, and listeners stay subscribed, so the next word reaches them at once.
Each muted span ends with a discontinuity marker, which players treat as intentional silence.
The same is available on `Audio.Encoder` as the new `muted` knob; keep `enabled: false` for a stop the rendition does not come back from soon.
A viewer that read `enabled: false` in the catalog as "muted" no longer sees one; publish that state in your own catalog section or data track.

### The capture graph renders to no output device ([#7881](https://github.com/moq-dev/moq/pull/7881))

`Audio.Capture`'s and `Audio.Encoder`'s `root` now sit in an `AudioContext` built with `sinkId: { type: "none" }`, which shortens the bursts capture hands the encoder.
Tapping `root` for analysis works as before, but where the browser supports `sinkId`, anything connected to that context's `destination` is no longer heard.
To monitor the microphone, play the track through a context of your own.

### `maxAge: null` is unlimited, and the catalog takes the zero default ([#7729](https://github.com/moq-dev/moq/pull/7729))

`Broadcast`'s `maxAge` input accepts `null` for no publisher limit on its media tracks; omitted is still 30 seconds (`Container.MAX_AGE` from `@moq/hang`). With `null`, on-demand audio keeps 30 seconds of raw PCM, since raw history needs a finite bound.
The catalog track now advertises `@moq/net`'s zero default instead of `Number.MAX_SAFE_INTEGER`, as Rust's catalog does. A late viewer still reads an unchanged catalog, since only a superseded group goes stale.
Tracks an application creates on `broadcast.out.active` follow `@moq/net` and default to a zero max age; pass `maxAge: null` (or a window) where readers reach back for history.

### The catalog declares `media.join.interval` and moves `clock` to `media.clock` ([#7652](https://github.com/moq-dev/moq/pull/7652))

`Broadcast.catalog` advertises the page's wall-clock mapping as `media.clock` instead of the root `clock`; read `catalog.media?.clock` in a `mutate` callback.
When the catalog first lists a video or audio rendition, the broadcast also declares the longest group among its renditions as `media.join.interval`, which an HLS or DASH export cuts its segments on, and keeps it for the network broadcast.
The video encoder offers its `keyframeInterval` (2000 ms by default) and the audio encoder its `groupDuration`.
A custom producer that wants its rendition exported sets `rendition.joinInterval` to its longest group before its config lists it.

### `muted` and `invisible` keep capture open

`<moq-publish muted>` and `invisible` now stop only the encoder, so the microphone and camera stay open and the browser's capture indicators stay lit.
Unmuting no longer waits on getUserMedia, a new AudioContext, or a camera reopen.
A camera source opens both devices even when it starts muted or hidden.
To release each device while it is muted or hidden, as before, set `capture="release"`.

### Element reflection and invalid configuration

Property and built-in UI changes now reflect into attributes. Invalid source/preview/backend/announce modes, URLs, and version lists throw instead of selecting defaults; remove an attribute to use its default.
Catch those property setter errors. A browser reports malformed markup through its normal `error` event, and the element suspends media until those invalid attributes are corrected or removed. A valid property assignment also corrects that attribute. An empty, duplicate, or unsupported `versions` list now throws from the setter instead of failing on `el.connection.error`; check a list up front with `Net.Connection.checkVersions`.
A `File` source reflects as `source="file"` while retaining the selected `File`; reflection does not reopen the picker or replace it with a source selector.

### `announce="never"` is gone

A broadcast that is never announced has no route at the relay, so nobody could subscribe to it.
Use `announce="always"` or `"source"`, and give a broadcast that should stay unlisted a hidden name with a `.`-prefixed segment, such as `room/.me`: discovery leaves it out, but it is still subscribable by name.
An element still set to `never`, or any other invalid value, throws and does not announce; `announce` then reads `undefined`.

### Time units come from `Clock`

`Net.Time.Milli` and the other duration units moved to `@moq/clock`, which `@moq/publish` re-exports as `Clock`.
Replace `Net.Time.Milli` with `Clock.Milli`, or import from `@moq/clock` directly.

### `Broadcast.out.active` is read-only

`Broadcast.out.active` (formerly `Broadcast.net`) is a `Getter` instead of a writable `Signal`.
Read it with `get` or `peek` as before; the broadcast alone replaces the producer.

### AAC encoding support is a `Level`

`Support.Audio.aac` is `"full" | "none"` like `opus`, instead of a boolean.
Replace `aac === true` with `aac === "full"`.

### Video tracks advertise refresh (#6048)

Every `Broadcast.video()` track now advertises a refresh ratio of 2, so a producer registered there must open a group with a keyframe whenever `track.demand().wanted` passes the largest group.
The bundled `Encoder` already does; a custom producer has to as well.

### A disabled rendition stays in the catalog (#4915)

`enabled: false` keeps the rendition in the catalog with `enabled: false` instead of removing it, and viewers skip it.
Code that read a missing rendition as disabled should check `catalog.video?.renditions[name]?.enabled === false`.

### Tracks persist for the broadcast's life (#5068)

`Rendition.close()` no longer closes the network track.
A `maxAge` change, or replacing a closed rendition track, recreates `broadcast.out.active`, and registering a name under a different kind on the same network broadcast throws.

### `OpusConfig.usedtx` is removed

Opus DTX is always off, since Chromium's DTX output shifts the audio timeline.
Remove the field; a plain-JS caller still passing it is ignored.

## 0.4 -> 0.5

### Publish takes an origin

Pass `origin: connection.origin` to `Publish.Broadcast` instead of a `connection` signal.
