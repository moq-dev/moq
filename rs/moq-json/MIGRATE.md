# Migrating moq-json

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### A refused timestamp is `Error::Net(moq_net::Error::Timestamp(_))` ([#14799](https://github.com/moq-dev/moq/pull/14799))

Match it where you matched `Error::Net(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))` on a write. Its `moq_net::TimestampError` names the mistake, and `Start` the lowest start the track still takes.

## 0.5 -> 0.22

### Writes take a value and a timestamp ([#8938](https://github.com/moq-dev/moq/pull/8938))

Snapshot `update(&value, at)`, `mutate(f, at)`, and `modify(at)`, stream `append(&value, at)`, and window `push(&value, at)` and `pop(count, at)` take a required `moq_net::Timestamp`, where `update` and `append` took `impl Into<moq_net::Timed<&T>>` and the rest took no time.
Nothing is stamped for you any more: replace `update(&value)` with `update(&value, at)`, and `update(Timed::from(&value).at(at))` with `update(&value, at)`.
`at` must suit the track. `Info::default()` now creates a scale-less track, which takes `Timestamp::unscaled(key)`; to keep stamping capture times, create the track with `.with_timescale(moq_net::Timescale::MILLI)` and pass times from your own clock.

A mismatch is refused with `Error::Net(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))` before anything is written.

Timestamps must not go backwards: a write that opens a group (a snapshot, or a window header) must start past every group the track holds, and a frame older than the one before it in its group is refused.

```rust
// Before
producer.update(&value)?;
// After
producer.update(&value, moq_net::Timestamp::unscaled(key))?;
```

### Consumers return `Timed<T>` ([#5677](https://github.com/moq-dev/moq/pull/5677), [#8638](https://github.com/moq-dev/moq/pull/8638))

Snapshot, stream, and window `next` / `poll_next` return `moq_json::Timed<T>` instead of the bare value: read `.value` for the value and `.at` for the frame's `moq_net::Timestamp`, which on a scale-less track is `Timestamp::unscaled` at the group's key.
A window event's `.value` is the `Event` that `next` used to return; a record restated by a group header carries the header frame's time.
Snapshot `next` now yields each state in order, skipping every group a newer one supersedes (see the entry below); call `latest` / `poll_latest` for the old collapse-to-newest read.

### Snapshot consumers subscribe themselves ([#7736](https://github.com/moq-dev/moq/pull/7736), [#8907](https://github.com/moq-dev/moq/pull/8907))

`snapshot::Consumer::new` takes the track, a `moq_net::track::Consumer`, instead of a `track::Subscriber`, and subscribes to it itself as a live join at `Config::delay` (default zero) and `Config::priority` (default 0), with default preferences otherwise.
Pass `broadcast.track(name)?` rather than `broadcast.track(name)?.subscribe(..).await?`, or `producer.consume()` for an in-process `track::Producer`.
A refused or failed subscription surfaces from the first read, or from `info()` (`poll_info`), which returns the track's `moq_net::track::Info` once the subscription resolves.
No handle to that subscription leaves the consumer, so its ranges and order can no longer be set.

`next()` yields each state in order, skipping every group a newer one supersedes, and `latest()` skips to the newest without waiting for a lower group the track still owes.
A reader that trails a playhead sets `Config::delay` to how far behind the live edge it reads, which keeps superseded groups within it deliverable as far as the track's `max_age` allows.
To replay a snapshot track's whole history, read its groups yourself and feed them to a `snapshot::Decoder`, or publish a `stream` track when every state must survive, or a `window` track for a bounded recent history.

### Compression moves to the track

`Compression`, every `Config::compression` field, the `with_compression` setters, `Error::Flate`, `Error::Desync`, `stream::Encoder::reset`, and `stream::Decoder::reset` are gone, along with the moq-flate dependency.
Frames are plain JSON: create the track with `moq_net::track::Info::default().with_compression(moq_net::track::Compression::Deflate)`, and moq-net compresses each group on the wire and hands every reader plain frames.
Drop the `compression` field from your producer and consumer configs and delete `reset` calls: a consumer reads a compressed track with no setting of its own.
`stream::Config` and `window::consumer::Config` are now empty, kept for options to come; build them with `Default`.
Frames an older moq-json publisher compressed itself are not inflated for you, so move a track's publisher and its readers to this release together.
Every frame is charged its JSON size against the 32 MiB group budget, as a compressed one already was.
moq-flate is retired; see moq-net's migration guide.

### Groups roll on joiner demand

`snapshot::Config::delta_ratio` and `window::ProducerConfig::op_ratio`, with `with_delta_ratio` and `with_op_ratio`, are replaced by `snapshot::Config::deltas` and `window::Config::ops` (both default `true`, set with `with_deltas` and `with_ops`).
Set `deltas: false` where you set `delta_ratio = 0`, and `ops: false` where you set `op_ratio = 0`.
A group no longer rolls on a byte ratio: create the track with a refresh ratio, `Info::default().with_refresh(moq_net::track::Refresh::default().with_ratio(8))` (8 matches the old default), and drive the snapshot or window `Producer::refresh` (or `poll_refresh`) beside your edits, so a joiner past the ratio gets the value or window restated in a new group.
Without a refresh ratio or interval, a group rolls only when it outgrows its size cap.
An `Encoder` user restates with `Encoder::snapshot()` each time the track's `Demand::refresh` (`poll_refresh`) resolves.

`Encoder::value` (and so `Producer::modify`/`mutate`) now holds the last committed value: a rejected publish no longer carries into the next edit, so retry the edit yourself if you still want it.

### Window configs are named by role ([#8938](https://github.com/moq-dev/moq/pull/8938), [#9924](https://github.com/moq-dev/moq/pull/9924))

`window::ProducerConfig` is `window::Config` (also reachable as `window::producer::Config`), and `window::ConsumerConfig` is `window::consumer::Config`, which `window::Decoder::new` also takes.
`window::Config::checkpoint_records` is `Option<NonZeroUsize>`, and `with_checkpoint_records` takes a `NonZeroUsize`: pass `NonZeroUsize::new(n).unwrap()`.

### Finishing a producer returns a `Finished` handle ([#8395](https://github.com/moq-dev/moq/pull/8395))

`snapshot::Producer::finish`, `stream::Producer::finish`, and `window::Producer::finish` take `self` and return `Result<Finished<T>>`, where they took `&mut self` and returned `Result<()>`.

Keep the `Finished` to read the ended track (`consume()`, `demand()`, and for a window `window()` and `range()`); drop it otherwise.

The producers are `Clone` and share state: a holder that keeps its producer finishes a clone, `producer.clone().finish()?`.

### `snapshot::Producer::abort` is removed ([#10616](https://github.com/moq-dev/moq/pull/10616))

Drop the producer and every clone of it instead of calling `abort(err)`: the track ends unfinished, and no error code reaches readers.
To refuse a track with a code, reject its request before accepting it.
`stream` and `window` tracks have a single incarnation: don't drop a producer and create another under the same name while a reader may still want it. Keep it while idle, or publish under a new name or broadcast.

### `stream::Pending` is gone ([#10686](https://github.com/moq-dev/moq/pull/10686))

`stream::Encoder::encode` returns `Result<Bytes>` instead of a `stream::Pending`: use the bytes where you read `pending.payload()`, and drop the `commit()` call.

### Async wrappers are opt-in

Enable the `async` Cargo feature to keep awaiting the consumers' `next`: `moq-json = { version = "...", features = ["async"] }`. This also applies with `default-features = false`.
The feature is off by default; `poll_next` stays available without it, as do the new `poll_latest`, `poll_info`, and producer `poll_refresh`, whose `latest`, `info`, and `refresh` wrappers need the feature too.
The generated consumer wrappers no longer require `T: Unpin`.

### Demand is read through `demand()`

Call `producer.demand().wanted()`, a `bool`, instead of `producer.is_used()`. Hold the `Demand` and await `wanted_changed()` (`poll_wanted_changed`) to follow it.

### Duplicate keys are refused

Every decoder refuses a frame in which a JSON object repeats a key with `Error::DuplicateKey`, where a snapshot delta used to fail with `Error::Json` and every other frame kept the last copy.
Match `DuplicateKey` wherever you handle `Error::Json` for a malformed frame, and fix any publisher that writes a repeated key.

### Readers read past a failed group ([#9847](https://github.com/moq-dev/moq/pull/9847))

The snapshot and window consumers read past a group that failed for any reason, a publisher's group abort included, where they used to end with that error.

### `diff` is private ([#8298](https://github.com/moq-dev/moq/pull/8298))

`moq_json::diff` and `moq_json::Diff` are no longer public. Vendor a JSON Merge Patch library if you used them.

## 0.3 -> 0.4

### Configs split by role (#3718)

`compression: bool` is a `Compression` enum, and options that own a track live in each mode's `producer::Config` and `consumer::Config`.
`lock()` is `modify()?`, and a guard that fails to publish on drop aborts the track (#3644).
Set `Compression::Deflate` where you set `true`.
