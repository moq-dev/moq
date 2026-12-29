# Migrating @moq/watch

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### Boolean attributes fail closed, and delay bounds require `delay="auto"`

Boolean attributes now accept only bare presence, the attribute name, `true`, `1`, `false`, or `0`, with whitespace and case ignored. Values such as `"yes"`, `"no"`, `"on"`, `"off"`, and misspellings now suspend `<moq-watch>` until corrected or removed. Update generated markup to use a supported value, for example `muted="true"` or `muted="false"`.

`delay-min` and `delay-max` are now rejected whenever an author-written bound appears with a non-`"auto"` `delay`, regardless of attribute order. Remove the bounds before setting a fixed delay, or assign `el.delay` so the element can clear its own reflected bounds.

## 0.6 -> 0.22

### `buffer` is `lookahead` ([#8057](https://github.com/moq-dev/moq/pull/8057), [#10716](https://github.com/moq-dev/moq/pull/10716))

Rename `buffer` to `lookahead` on `<moq-watch>` (attribute, property, `controls`), `new Player({...})`, `player.in`, and `new Sync({...})`: `<moq-watch buffer="30s">` is `<moq-watch lookahead="30s">`, and `el.buffer = 30_000` is `el.lookahead = Clock.Duration.secs(30)`.
A `buffer` attribute or input is no longer read.

### `announced` is `follow`, and off stays on one publisher ([#7189](https://github.com/moq-dev/moq/pull/7189), [#10716](https://github.com/moq-dev/moq/pull/10716))

Rename `announced` to `follow` on `new Watch.Broadcast({...})`, `new Watch.Player({...})`, `broadcast.in`, `player.in`, and `<moq-watch>` (`<moq-watch follow="false">`, `el.follow = false`); its default is unchanged.
An `announced` attribute or input is no longer read.
With `follow` off, the player no longer moves to a later publisher at the same path.
Turn `follow` on to follow restarts.

### Player inputs and `<moq-watch>` controls nest by media kind

Move each per-media input under `video`, `audio`, or `text`, on `new Player({...})`, on `player.in`, and on the element's `controls`:

| Before | After |
| --- | --- |
| `target` | `video.target` |
| `canvas` | `video.canvas` (Player only) |
| `visible`, `backend` | `video.visible`, `video.backend` |
| `volume`, `muted` | `audio.volume`, `audio.muted` |
| `captions` | `text.target` |
| `container` | `text.container` (Player only) |

For example, `new Player({ canvas, muted })` becomes `new Player({ video: { canvas }, audio: { muted } })`, and `el.controls.volume` becomes `el.controls.audio.volume`.
`paused`, `delay`, and `lookahead` (formerly `buffer`) stay flat, as do the element's attributes and their properties (`el.muted`, `el.captions`, ...).
Pin an audio rendition the new way, with `controls.audio.target` or `new Player({ audio: { target: { name } } })`.

### `<moq-watch>.player` and the plumbing outputs are gone ([#8296](https://github.com/moq-dev/moq/pull/8296))

- `el.player.X` is `el.X`: the element exposes the same `broadcast`, `video`, `audio`, `emitter`, `renderer`, `sync`, `text`, and `textRenderer`.
- `Video.Renderer.out.frame` is gone: read `out.timestamp`. `Video.Decoder.out.frame` is gone: test `out.timestamp.peek() !== undefined`.
- `Video.Decoder.out.jitter` and `Audio.Source.out.jitter` are gone, with no replacement; read `Sync.out.delay` for the playout delay.

### Element reflection and invalid configuration ([#6904](https://github.com/moq-dev/moq/pull/6904), [#8088](https://github.com/moq-dev/moq/pull/8088), [#10716](https://github.com/moq-dev/moq/pull/10716))

Property and built-in UI changes now reflect into attributes. Invalid rendering/catalog modes, URLs, numbers, durations, and version lists throw instead of selecting defaults; remove an attribute to use its default.
Catch those property setter errors. A browser reports malformed markup through its normal `error` event, and the element suspends media until those invalid attributes are corrected or removed. A valid property assignment also corrects that attribute. An empty, duplicate, or unsupported `versions` list now throws from the setter instead of failing on `el.connection.error`; check a list up front with `Net.Connection.checkVersions`.
`broadcast`, `connection`, `video`, `audio`, `emitter`, `renderer`, `sync`, `text`, and `textRenderer` are TypeScript `readonly` fields. Configure the existing components through their inputs and `controls` instead of replacing them; use a headless `Player` for a different pipeline.
`follow=false` reflects as `follow="false"`; `captions` and `catalog-format` now reflect too.
Discard an element with `el.close()` instead of `el.signals.close()`; `signals` remains for subscriptions.

### Muting preserves the selected volume ([#6895](https://github.com/moq-dev/moq/pull/6895))

`<moq-watch>` keeps `muted` and `volume` independent, in either attribute or property order.
Muting no longer writes zero to the `volume` property or attribute, and unmuting keeps the selected level, including zero.
Setting `volume = 0` no longer sets `muted = true`, and setting a positive volume no longer clears mute.
Set `el.muted` explicitly to change mute state; read it instead of `el.volume === 0` to identify mute.
For audible state, check both: `!el.muted && el.volume > 0`.
Audio downloads still stop at zero volume, independently of the mute control.
Programmatic level changes preserve mute; the UI slider still explicitly unmutes when moved above zero.

### Durations and times are `Clock` types ([#6481](https://github.com/moq-dev/moq/pull/6481), [#8295](https://github.com/moq-dev/moq/pull/8295))

`Net.Time.Milli` and the other number units are gone. Durations are `Duration` and instants `Instant` from `@moq/clock`, which `@moq/watch` re-exports as `Clock`: pass `Clock.Duration.millis(n)` where you passed `n` milliseconds, and read `.asMillis()`.
This covers a numeric `Delay` (`el.delay`, `controls.delay`, the `delay` input), `lookahead`, `Sync.now()`, and every `timestamp`, `delay`, and `maxDelay` output. The `delay` and `lookahead` attributes take duration strings such as `"500ms"` or `"30s"`.

### Outputs are read-only, and smaller renames ([#7222](https://github.com/moq-dev/moq/pull/7222), [#9921](https://github.com/moq-dev/moq/pull/9921))

- Every `*Output` type (`BroadcastOutput`, `SyncOutput`, `Audio.{Decoder,Emitter,Source}Output`, `Video.{Decoder,Source}Output`, `Text.SourceOutput`) declares `Getter` fields instead of `Signal`. Reads are unchanged; stop writing through them.
- `Audio.Emitter.source` and `Audio.EmitterProps.source` are `decoder`: `new Audio.Emitter({ source: decoder })` is `new Audio.Emitter({ decoder })`.
- `Video.Stats.frameCount` is `frames`, and `Video.Stats.bytesReceived` and `Audio.Stats.bytesReceived` are `bytes`. Both `Stats` gain required fields (`late`, `errors`, `stalls`, `stalled`, ...), which matters only to code that builds one.
- `<moq-watch>`'s `catalog` getter returns the catalog assigned for `"manual"` mode, matching its setter. Read the catalog being played from `el.broadcast.out.catalog`.
- `parseCatalogFormat` is gone from `@moq/watch/element`; set the `catalog-format` attribute or `catalogFormat` property and let the element validate it.
- `Text` exports only `Renderer`, `Source`, `renderable`, and their types.

### `Sync` drops its duplicate and decoder-only surface ([#6438](https://github.com/moq-dev/moq/pull/6438))

Read `Sync.out.delay` instead of `Sync.out.jitter`, and the element's `sync.out.delay` instead of its `jitter` getter; they always held the same value.
Stop passing `probe` to `new Sync(...)`; it was never read.
`Sync.now()` returns `Clock.Duration | undefined`.
`received`, `wait`, and `register` are internal to the built-in decoders, and `epoch` and `skipped` are gone: `wait` now resolves `true` to present the frame or `false` to drop it.
`<moq-watch>` no longer observes `reload`, `latency`, `latency-min`, or `jitter`, nor has the `latency`, `latencyMin`, `latencyMax`, or `reload` properties; use `follow`, `delay`, and `lookahead` (see 0.5 -> 0.6, where `follow` is still `announced` and `lookahead` is still `buffer`).

### Staleness is `maxDelay`

Rename `Sync.out.maxAge` to `Sync.out.maxDelay`.

### `"auto"` delay is measured ([#4162](https://github.com/moq-dev/moq/pull/4162))

`"auto"` is sized from how late frames arrive instead of derived from RTT.
A `Duration` `delay` is taken literally instead of having the rendition's own delay added on top, and `"auto"` with no decoder registered resolves to 0 instead of 100 ms.

### Players claim a viewer target from the catalog ([#8018](https://github.com/moq-dev/moq/pull/8018))

`<moq-watch>` and `@moq/room` now hold a viewer on their connection's `viewers` for as long as they download, with a ceiling taken from the catalog, so a relay that probes raises the receive estimate toward the best enabled rendition.
A headless `Player` does the same when given `viewer: { viewers: connection.viewers }`; without it nothing changes.
Override the ceiling with `viewer.max` (`controls.viewer.max` on the element), or set it to `0` to claim nothing.

### `probe` gives way to the viewer grant ([#8061](https://github.com/moq-dev/moq/pull/8061))

`PlayerInput.probe` is gone: pass `viewer: { viewers: connection.viewers }` (see "Players claim a viewer target from the catalog"). `Video.SourceInput.probe` is `rate`, the receive rate in bits per second video may spend; to select from the whole connection estimate as before, derive it: `new Signals.Derived([connection.probe], (p) => p?.estimatedRecvRate)`. An unknown rate now holds the last selection instead of jumping to the best rendition.

### `video.target.bitrate: 0` selects the lowest rendition ([#8018](https://github.com/moq-dev/moq/pull/8018))

`bitrate` is a maximum, so `0` now selects the lowest rendition with a known catalog bitrate, unless `target.name` pins an available rendition.
Previously, with a PROBE estimate, `0` let the estimate pick the rendition, as an omitted bitrate does.
To select from the estimate, omit `bitrate` (or set it to `undefined`) instead of `0`.

### A disabled rendition is deselected; a declared silence is not a stall ([#7942](https://github.com/moq-dev/moq/pull/7942))

The audio and video sources no longer keep a rendition selected, and subscribed, once its publisher disables it and no enabled one remains: they deselect it, as the hang draft's MUST NOT select requires, and select it again when it re-enables.
Push-to-talk no longer needs that hold, since `@moq/publish` mutes by sending nothing instead of disabling.
When a publisher declares where its audio ends, the player fills the silence that follows with comfort noise at most -60 dBFS, and counts it as neither an underrun nor a stall: `stalled` stays false and the buffering indicator stays hidden.

### Disabled renditions are never selected ([#4915](https://github.com/moq-dev/moq/pull/4915))

A rendition the catalog marks `enabled: false` is skipped, even when named.
With no video rendition selectable, the picture clears to black.

### The broadcast status adds `"connecting"` and `"error"` ([#8488](https://github.com/moq-dev/moq/pull/8488))

`Status` (`Broadcast.out.status`) is `"connecting" | "offline" | "loading" | "live" | "error" | "unsupported"`, and starts as `"connecting"`. Add arms to a `switch` over it: treat `"connecting"` (no session) as unknown rather than ended, and `"error"` as a refusal whose reason is in `Broadcast.out.error`.

### A newer catalog reports `unsupported` ([#5995](https://github.com/moq-dev/moq/pull/5995))

Handle `"unsupported"` in `Broadcast.out.status` by asking the viewer to update their player.
This status replaces `"offline"` for a fetched catalog needing a newer reader and `"loading"` for a manual one.
It is separate from `"error"`, also new, which reports an origin refusal through `Broadcast.out.error`.

### A cleanly ended catalog keeps playing ([#6151](https://github.com/moq-dev/moq/pull/6151))

When the catalog track ends cleanly, the player keeps its catalog and `"live"` status until the broadcast closes or is withdrawn, instead of going `"offline"` at once.
Wait for `Broadcast.out.status` to report `"offline"` to learn that a finished broadcast ended, not for the catalog to clear.

### The `hangz` catalog format is gone ([#7046](https://github.com/moq-dev/moq/pull/7046))

`CATALOG_FORMATS` is `["hang", "msf", "manual"]`. Replace `catalog-format="hangz"` with `"hang"`; `@moq/net` compresses `catalog.json` on the wire.

### Decoder support checks are gone ([#8956](https://github.com/moq-dev/moq/pull/8956))

`Video.Decoder.supported`, `Audio.Decoder.supported`, `Video.Supported`, and `Audio.Supported` are removed, and `Video.Source` and `Audio.Source` no longer take `supported`: delete the prop. Sources always use the WebCodecs probe, with the libav fallback for audio. `Sync.out.reference` is gone too.

### `Video.Source.out.error` is an `Error` ([#6481](https://github.com/moq-dev/moq/pull/6481))

`Video.SourceError` is gone, and `Video.Source.out.error` holds an `Error` instead of the `"unsupported"` string, like every other `out.error`.
Replace `error === "unsupported"` with `error?.name === "NotSupportedError"`.

### `Broadcast.relativeBroadcast` is internal ([#6481](https://github.com/moq-dev/moq/pull/6481))

`relativeBroadcast` is gone from the published types; the decoders resolve each rendition's broadcast themselves.
Read the media through `Video.Decoder` or `Audio.Decoder` instead.

### AAC decoding support is a `Level` ([#6243](https://github.com/moq-dev/moq/pull/6243))

`Support.Audio.aac` is `"full" | "partial" | "none"` like `opus`, instead of a boolean, since the libav fallback now decodes AAC where `AudioDecoder` is missing.
Replace `aac === true` with `aac !== "none"`, or with `aac === "full"` to require a native decoder.

### CMAF decoding loads on demand ([#6219](https://github.com/moq-dev/moq/pull/6219))

Allow your bundler to emit and serve the dynamic `@moq/hang/cmaf` chunk when using CMAF renditions.
Legacy and LOC playback do not download it; player calls and catalog formats are unchanged.
Replace access through `Watch.Hang.Container.Cmaf` with an import from `@moq/hang/cmaf`.

## 0.5 -> 0.6

### Delay attributes need a unit (#3396, #3817)

`latency`, `latency-min`, `latency-max`, and `jitter` are `delay` and `buffer`, each with a unit.
`reload` is `announced`.

```html
<moq-watch url="..." name="demo" delay="100ms" buffer="30s" announced></moq-watch>
```

### `Watch.Broadcast` is `Watch.Player`

Rename `Watch.Broadcast` to `Watch.Player` and pass `origin: connection.origin` instead of `connection`.
