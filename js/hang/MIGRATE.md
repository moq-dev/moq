# Migrating @moq/hang

How to update your code for each breaking change, newest first.

## 0.5 -> 0.22

### Times are `@moq/clock` types ([#5706](https://github.com/moq-dev/moq/pull/5706), [#8295](https://github.com/moq-dev/moq/pull/8295))

Container times are `Duration`s from `@moq/clock` (also `Net.Clock.Duration`) instead of `Time.Micro` and `Time.Milli` numbers: `Container.Frame.timestamp` and `duration`, `BufferedRange.start` and `end`, `Format.end`'s result, the `Container.Read` gap and end fields, and the times passed to `Legacy.Producer.encode`, `cut`, `discontinuity`, and `Legacy.encodeFrame`.
Read whole microseconds with `Math.floor(frame.timestamp.asMicros())`, and pass `Duration.micros(us)` or `Duration.millis(ms)`.

### Container reads are a tagged union ([#7681](https://github.com/moq-dev/moq/pull/7681))

`Container.Consumer.next()` returns a `Container.Read` union instead of an object with optional `frame` and continuity counters, and `Consumer.discontinuity` is gone.
Switch on `kind`: `frame` carries `frame` and `group`, `gap` carries `timestamp` and `duration`, and `end` carries `group` and `end`.
Reset decoder state on `gap`, and process `end` as the declared media end rather than testing `continuous` or `discontinuity`.
Following `@moq/net`, a read's `group` is a `bigint`: compare group sequences as bigints, such as `read.group === 3n`.

### `Container.Consumer` takes a `delay` ([#4917](https://github.com/moq-dev/moq/pull/4917), [#7311](https://github.com/moq-dev/moq/pull/7311), [#7597](https://github.com/moq-dev/moq/pull/7597))

`ConsumerProps.maxAge` is `delay: GetterInit<Container.Delay>`, where `Container.Delay` is `{ min?: Duration | null; max?: Duration | null }`. An omitted `max` is zero; an omitted `min` makes the subscription reach back as far as `max` allows, while the consumer's own start reads it as zero. A leftover untyped `maxAge` is ignored.
Replace `maxAge: ms` with `delay: { max: Duration.millis(ms) }`, or derive it from a signal. `max: null` is no limit.
`min` is the playout delay: the consumer starts at the group covering the live edge less `min` plus any `warmup`. `max` bounds how late the reader falls: a missing group is given up once the group past it begins `max` behind the newest content.
`Container.subscription(delay)` builds the subscription that places that start.

### The root `clock` moves into a `sync` section ([#7652](https://github.com/moq-dev/moq/pull/7652), [#8977](https://github.com/moq-dev/moq/pull/8977))

The catalog root gains an optional `sync` section (`Catalog.TimelineSchema`, type `Catalog.Timeline`) holding what applies to every audio and video track: `clock`, moved from the root, and `interval`, the longest GOP in whole milliseconds.
The `RootSchema` `clock` field is gone, and a root `clock` from an older publisher is ignored.
Read `catalog.sync?.clock` instead of `catalog.clock`, and write `catalog.sync = { clock }` instead of `catalog.clock = clock`.
A publisher that wants its broadcast exported as HLS or DASH declares `sync.interval`, promising every audio and video track starts a group at least that often, and keeps it fixed for the broadcast.
A `null` or malformed `sync`, or a non-positive `interval`, refuses the whole catalog: omit `interval` when making no promise.

### The root archive is gone

`Catalog.ArchiveSchema`, `Catalog.ARCHIVE_VERSION`, the root `archive` field, and the `Timeline` module are gone, with no record track replacing them.
An HLS or DASH export reads the media tracks directly, numbering segments on the catalog's `sync.interval` grid.
`Catalog.MOQ_EPOCH_UNIX_MILLIS` is unchanged.

### Catalogs are refused whole when malformed ([#7035](https://github.com/moq-dev/moq/pull/7035), [#8920](https://github.com/moq-dev/moq/pull/8920))

`Catalog.VideoSchema` and `AudioSchema` no longer accept the legacy `video: [{ track, config }]` and `audio: { track, config }` forms.
Parsing refuses the whole catalog for a malformed rendition (a wrong-typed or out-of-range field, a known codec string without valid parameters, a container without a string `kind`, a zero dimension, sample rate, or channel count), a section of the wrong type or `null`, or a repeated member.
`checkRenditions`, `encode`, and `watch` throw the new `Catalog.DuplicateRendition` for one ID naming both a video and an audio rendition.

### Compression moves to the track ([#7046](https://github.com/moq-dev/moq/pull/7046))

`Catalog.CompressionSchema`, `Compression`, `KnownCompression`, `compressionSupported`, and `TRACK_COMPRESSED` are gone, as is the `compression` field of JSON and binary track configs.
Read `Catalog.TRACK` (`catalog.json`) whether or not the publisher compresses it: `@moq/net` hands every reader plain frames. Compress a track with `compression: "deflate"` on its `@moq/net` track info instead.
An old catalog's `compression` key on a data track stays an unknown member, and its frames are still app-level DEFLATE nothing here inflates.

### `Catalog.watch` yields timed catalogs ([#8907](https://github.com/moq-dev/moq/pull/8907))

`Catalog.watch(broadcast)` yields `{ value, at }` instead of the root, and takes an optional `{ delay }`: `at` is when that catalog takes effect. A nonzero `delay` keeps every update readable in order until it falls `delay` behind the live edge; hold one read before playback reaches `at`, and apply the first, a late one, or one on a scale-less track at once.
Change `for await (const root of Catalog.watch(b))` to `for await (const { value: root } of Catalog.watch(b))`.

### `Catalog.wallClockTime` returns a `Wall` ([#10716](https://github.com/moq-dev/moq/pull/10716))

`Catalog.wallClockTime(clock, pts, ptsTimescale)` returns a `Net.Clock.Wall` instead of a `Date`. Call `.asUnixMillis()` where you used `.getTime()`.

### `@moq/hang/util` is gone ([#10683](https://github.com/moq-dev/moq/pull/10683))

Import `Aac`, `Opus`, and `Hex` from `@moq/hang/catalog` instead: `import { Aac, Opus, Hex } from "@moq/hang/util"` becomes `import { Aac, Opus, Hex } from "@moq/hang/catalog"`, with the same functions and signatures.
`Gesture`, `Hacks`, and `Libav` are no longer public. `<moq-watch>`/`<moq-publish>` and the `@moq/watch`/`@moq/publish` APIs load the libav polyfill themselves. An app that called `Libav.polyfill()` directly installs `@kixelated/libavjs-webcodecs-polyfill` with `@moq/libav` and calls `load({ LibAV, polyfill: true })` itself; the stock polyfill refuses `mp4a` strings, so configure AAC decoders with `codec: { libavjs: { codec: "aac" } }`, as the bundled loader did.

### `@moq/loc` is `Container.Loc` ([#6517](https://github.com/moq-dev/moq/pull/6517), [#9924](https://github.com/moq-dev/moq/pull/9924), [#10683](https://github.com/moq-dev/moq/pull/10683))

`@moq/loc` is no longer published, and `Container.Loc` is hang's own module instead of a re-export of it: replace `import * as Loc from "@moq/loc"` with `import { Loc } from "@moq/hang/container"`.
`Loc.Producer` and `Loc.Source` are gone. `new Loc.Format(kind)` still decodes a LOC track into `Container.Frame`s, with `Duration` timestamps.
For the wire alone, `Loc.decode(bytes)` and `Loc.encode(frame)` handle one `Loc.Frame { timestamp: number; timescale?: Net.Time.Timescale; payload: Uint8Array }`:

- `Loc.Frame.timestamp` is the raw property value in units of `timescale`, or of the catalog's default (microseconds for LOC) when `timescale` is absent, not a `Time.Micro`. `Loc.Frame.keyframe` is gone.
- `decode` throws on a malformed frame or one without a timestamp.
- `encode` writes the 0x08 Timescale property when `timescale` is set, and throws a `RangeError` for a timestamp that is not a nonnegative safe integer.
- To publish, replace `Producer.encode(payload, micros, keyframe)` by writing frames yourself: start a group with `track.appendGroup(frame)` on a keyframe, and `group.writeFrame(frame)` otherwise, where `frame` is `{ payload: Loc.encode({ timestamp: micros, payload }), timestamp: Net.Time.Timestamp.fromMicros(micros) }`. Finish the open group with `group.finish()` before the next keyframe.

### CMAF decoding is a separate module

Replace `Container.Cmaf` with `import * as Cmaf from "@moq/hang/cmaf"`.
Its `Format`, `decodeInitSegment`, and `decodeDataSegment` remain synchronous.
The CMAF encoder (`createVideoInitSegment`, `createAudioInitSegment`, and `encodeDataSegment`) is removed; Hang publishers write Legacy or LOC instead.

### CMAF decodes at the frame timestamp ([#4826](https://github.com/moq-dev/moq/pull/4826))

A fragment's earliest sample presents at its moq-net frame timestamp; `tfdt` only orders the samples.
`Cmaf.decodeDataSegment(segment, init, timestamp)` and `Container.Format.decode(payload, timestamp)` take that `Net.Time.Timestamp`. An unscaled one, a scale-less track's group key, carries no time, so its samples present at `tfdt`.
Pass `frame.timestamp` after the payload. `Cmaf.decodeTimestamp` is gone.

### `Legacy.Producer` finishes instead of closing ([#6750](https://github.com/moq-dev/moq/pull/6750), [#8395](https://github.com/moq-dev/moq/pull/8395))

`Container.Legacy.Producer`'s constructor takes no `props` (`ProducerProps.timeline` went with the archive).

`close()` is `finish()`, which ends the track cleanly and returns a `Legacy.Finished`. `close(err)` is `close()`, which gives up the open group and releases the track unfinished; no error reaches readers.

### `cut` is `discontinuity` ([#4141](https://github.com/moq-dev/moq/pull/4141))

`Container.Legacy.Producer.cut(end?)` is `discontinuity(end?)`, which closes the group and publishes a break marker.
`cut(end?)` now closes the group without breaking the timeline, so rename every `cut` call that marked a pause or source switch.

### `Container.trackInfo` takes a `Duration` or `null` `maxAge` ([#7729](https://github.com/moq-dev/moq/pull/7729))

`TrackInfoOptions.maxAge` is a `Duration` (`Net.Clock.Duration`), or `null` for no publisher limit, and `trackInfo` returns a `@moq/net` `Track.InfoInit`. An omitted `maxAge` is still 30 seconds for media, now exported as `Container.MAX_AGE`.

### A container decode error rejects `Consumer.next()` ([#5942](https://github.com/moq-dev/moq/pull/5942))

A payload the format fails to decode, or a data track's marker sharing its group, now rejects `Container.Consumer.next()` with that error and ends the reader.
It used to truncate the group, log the error, and read the lost tail as a gap.
Handle the rejection as fatal; only a reset or evicted group still reads as a gap.

### Schema helpers narrow ([#6517](https://github.com/moq-dev/moq/pull/6517), [#9924](https://github.com/moq-dev/moq/pull/9924))

`Catalog.TrackSchema` and `Catalog.Track` are gone: use `{ name: string }`.
`Catalog.u8Schema`, `u53Schema`, `nonzeroU53Schema`, `hexSchema`, and `RelativeBroadcastSchema` are no longer exported. `u8()`, `u53()`, `U8`, `U53`, `Hex`, and `RelativeBroadcast` remain.

### One `enabled` flag replaces `stalled` ([#4915](https://github.com/moq-dev/moq/pull/4915))

`Catalog.Stalled` is gone, `VideoConfig.stalled` is `enabled` with the meaning inverted, and `AudioConfig` gains `enabled`.
Replace a `config.stalled` check with `config.enabled === false`.

### The catalog root reserves `version` ([#5806](https://github.com/moq-dev/moq/pull/5806))

`version` is the oldest moq-hang draft that reads the catalog, and parsing throws `UnsupportedVersion` for one newer than this reader.
Rename an extension field that was called `version`.

### The catalog rendition cap is removed

`Catalog.MAX_RENDITIONS` and `Catalog.TooManyRenditions` are gone: `checkRenditions`, `encode`, and `watch` accept any number of renditions.
Delete `instanceof TooManyRenditions` checks. An application that wants a limit counts the `renditions` of each section itself.

## 0.4 -> 0.5

### The catalog's `timeline` entry is `archive`

@moq/hang reads the root catalog's `archive` entry instead of `timeline`, and wall time from the root `clock`.
Read `catalog.archive` instead of `catalog.timeline`, and `catalog.clock?.wall` instead of `catalog.timeline?.wall`.
