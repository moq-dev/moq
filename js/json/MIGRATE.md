# Migrating @moq/json

How to update your code for each breaking change, newest first.

## 0.4 -> 0.22

### Writes take a value and a timestamp ([#5070](https://github.com/moq-dev/moq/pull/5070), [#8938](https://github.com/moq-dev/moq/pull/8938))

`Snapshot.Producer.update(value, at)` and `mutate(fn, at)`, `Stream.Producer.append(value, at)`, and `Window.Producer.push(value, at)` and `pop(count, at)` take a required `Time.Timestamp`, where `update` and `append` defaulted it to `Time.Timestamp.now()` and the rest stamped the current time.
`at` must suit the track. A track from `createTrack(name)` is now scale-less and takes `Time.Timestamp.unscaled(key)`. To keep stamping wall time, create it with `timescale: Time.Timescale.MILLI` and pass `next(track, Time.Timestamp.now())`, `@moq/json`'s helper that moves a stamp tying the newest group's start one unit past it.
Timestamps must not go backwards: a write that opens a group must start past every group the track holds, and a frame older than the one before it in its group is refused.

```ts
// Before
producer.update(value);
// After
producer.update(value, Json.next(track, Time.Timestamp.now()));
```

### Consumers return `Timed` values ([#5099](https://github.com/moq-dev/moq/pull/5099), [#8638](https://github.com/moq-dev/moq/pull/8638))

The snapshot, stream, and window consumers' `next()` and async iterator yield `@moq/net`'s `Timed<T>`, `{ value, at }`, where `at` is the frame's `Time.Timestamp`: `Time.Timestamp.unscaled` at the group's key on a scale-less track.
A window event's `value` is the `Event` that `next()` used to return; a record restated by a group header carries the header frame's time.
A snapshot consumer's `next()` yields each state in order, skipping a group a newer one supersedes unless the consumer's `delay` keeps it deliverable (see the entry below); call `latest()` to skip to the newest, as `next()` used to.
Where you awaited `next()` for the newest value, read `(await consumer.latest())?.value`.
A caller that passes the result on as `any` or `unknown` still compiles, so search for every `next()` and `for await` rather than relying on type errors.

### Snapshot consumers subscribe themselves ([#7736](https://github.com/moq-dev/moq/pull/7736), [#8907](https://github.com/moq-dev/moq/pull/8907))

`Snapshot.Consumer`'s `track` option is the track itself, a `Track.Consumer` (`broadcast.track(name)`) or an in-process `Track.Producer`, instead of a `Track.Subscriber`. The consumer subscribes to it as a live join at its new `delay` option (a `@moq/clock` `Duration`, default zero) and `priority` option (default 0), with default options otherwise.
Call the consumer's new `close()` to end that subscription, where you closed your subscriber before.
No handle to the subscription leaves the consumer, so its ranges and order can no longer be set.

`next()` yields each state in order, skipping every group a newer one supersedes, and `latest()` skips to the newest without waiting for a lower group the track still owes.
A reader that trails a playhead sets `delay` to how far behind the live edge it reads, which keeps superseded groups within it deliverable as far as the track's `maxAge` allows.
To replay a snapshot track's whole history, read its groups yourself and feed them to a `Snapshot.Decoder`, or publish a `Stream` track when every state must survive, or a `Window` track for a bounded recent history.

### Compression moves to the track

The `Compression` type, every `compression` option, `Desync`, `Stream.Encoder.reset`, and `Stream.Decoder.reset` are gone, along with the `@moq/flate` dependency.
Frames are plain JSON: create the track with `compression: "deflate"` instead (`broadcast.createTrack(name, { compression: "deflate" })`), and `@moq/net` compresses each group on the wire and hands every reader plain frames.
Drop `compression` from producer, consumer, and decoder options, and delete `reset()` calls. A consumer reads a compressed track with no option of its own.
Frames an older `@moq/json` publisher compressed itself are not inflated for you, so move a track's publisher and its readers to this release together.
Every frame is charged its JSON size against the group's byte budget, as a compressed one already was.
`@moq/flate` is retired; see `@moq/net`'s migration guide.

### Groups roll on joiner demand

`Snapshot` `deltaRatio` and `Window` `opRatio` are replaced by `deltas` and `ops` booleans (both default `true`).
Pass `deltas: false` where you passed `deltaRatio: 0`, and `ops: false` where you passed `opRatio: 0`.
A group no longer rolls on a byte ratio: create the track with a refresh ratio, `refresh: { ratio: 8 }` (8 matches the old default), and the producer restates the value or window in a new group when a joiner asks.
Without a refresh ratio or interval, a group rolls only when it outgrows its size cap.
An `Encoder` user restates with `encoder.snapshot()` when the track's `demand().refresh` turns true.

`encoder.value` (and so `producer.mutate()`) now holds the last committed value: a rejected publish no longer carries into the next edit, so retry the edit yourself if you still want it.

### Window configs live on their classes ([#8938](https://github.com/moq-dev/moq/pull/8938))

`Window.ProducerConfig` is `Window.Producer.Config`, and `Window.ConsumerConfig` is `Window.Consumer.Config`.

### Schemas are any `{ parse }` validator ([#7601](https://github.com/moq-dev/moq/pull/7601), [#10695](https://github.com/moq-dev/moq/pull/10695))

`@moq/json` peer-depends on neither `@zod/mini` nor `zod`: a `schema` option is a `Schema<T>`, any object with `parse(value: unknown): T`.
Zod schemas still fit unchanged; drop `@zod/mini` and `zod` if nothing else of yours uses them.

### `Stream.Pending` is gone ([#10695](https://github.com/moq-dev/moq/pull/10695))

`Stream.Encoder.encode()` returns the payload `Uint8Array`: replace `encode(v).payload` with `encode(v)` and drop `commit()`.

### `diff` and `merge` are unexported ([#9924](https://github.com/moq-dev/moq/pull/9924))

`diff`, `merge`, and `Diff` are no longer exported. Vendor a JSON Merge Patch library if you used them. `next` and `deepEqual` remain.

### Duplicate keys are refused

Every decoder throws `DuplicateKey` for a frame in which a JSON object repeats a key, where `JSON.parse` used to keep the last copy.
Fix any publisher that writes a repeated key.

### Readers read past a failed group ([#9847](https://github.com/moq-dev/moq/pull/9847))

The snapshot and window consumers read past a group that failed for any reason, a publisher's group abort included, where they used to end with that error.

## 0.3 -> 0.4

### One options object (#3640)

Constructors take one options object.
Spread the config beside the track: `new Json.Snapshot.Consumer({ track, ...config })`.
