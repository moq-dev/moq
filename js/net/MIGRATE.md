# Migrating @moq/net

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### Choose compatible connection options

For both `Connection.connect` and `new Connection`, replace `websocket: { enabled: false }` with `websocket: false` and do the same for `webtransport`.
Remove `enabled: true` and keep any other options. Both transports default to enabled, and at least one must stay enabled.
Drop `algorithm` from each `serverCertificateHashes` entry. The hash is always SHA-256.

When passing a connected `transport` to `Connection.connect`, remove `versions`, `urlAuth`, `webtransport`, and `websocket`.
When using a binary `setupToken`, omit both `tokens` and `urlAuth`.

For `new Connection`, omit `share: true` when passing caller-owned origins, transport options, credentials, `urlAuth`, `backoff`, `timeout`, `goaway`, or `cost`.
Omit `share` to let the handle choose a private loop when needed, or set `share: false` to require one.

`Connection.ConnectProps` and `Connection.Props` are now unions. Replace `interface MyProps extends Connection.Props` with an intersection such as `type MyProps = Connection.Props & { name: string }`.
To omit a property while preserving the combinations, distribute `Omit` over the union with `type WithoutUrl<T> = T extends unknown ? Omit<T, "url"> : never`.
If `share` is a boolean variable, narrow it before including private options, for example `new Connection(share ? { url, share } : { url, share, tokens })`.

## 0.22.x (next patch)

### Resume fill groups at the requested frame

`FillGroups.accept(key, info?)` now starts a flight's group at `fill.frameStart(key)`.
Skip earlier frames before writing. Replaying from zero would label the first payload as the reader's resume frame.
Ordinary fills and subsequent groups still start at zero.

## 0.4 -> 0.22

### One `Origin.Route` handle owns what you publish ([#7806](https://github.com/moq-dev/moq/pull/7806), [#8292](https://github.com/moq-dev/moq/pull/8292))

`Origin.Producer.createBroadcast`, `dynamic`, and `broadcasts`, `Broadcast.Producer.announce` and `unannounce`, `Origin.Dynamic`, `Origin.Hop`, `Origin.isAnonymous`, and the `Route.default`, `Route.normalize`, and `Cost.zero` helpers are gone.
`origin.route(path, options?)` creates an `Origin.Route` that owns a new broadcast (`route.broadcast`). A route is visible at once unless created with `{ hidden: true }`; `announce()` and `withdraw()` toggle it, `announced` says which, and `close()` retracts it and closes its broadcast, as closing the broadcast does. `setCost(cost)` re-prices it.
`origin.claim(prefix, options?)` replaces `dynamic(prefix, route)` and returns an `Origin.Claim`: iterate `claim.requested()` as before, and answer each `Origin.Request` with `request.serve(source)` (was `accept(source)`), `request.reject(err)`, or `request.route(options?)`, which publishes a new broadcast at the requested path. A job's route carries its own identity, and announcing it (a hidden one on `announce()`) releases the waiting requesters, which resolve the job; closing it first refuses them as `Unroutable`. A remote `request(path)` that resolved through the claim is reset once the job announces, so remote readers should `follow(path)`. `claim.setCost(cost)` replaces `Dynamic.update(route)`.
`Origin.RouteOptions` (`cost`, `hidden`, `auth`, `identity`) replaces the `{ cost, hops }` route argument; hops are no longer set or read. The `Origin.Route` interface an announcement carried is now the read-only `Origin.RouteInfo` (`available`, `cost`, `draining`, `identity`).
Closing a handle from `origin.scope()` releases only that handle's broadcasts and routes; only the `new Origin.Producer()` handle closes the origin ([#6502](https://github.com/moq-dev/moq/pull/6502)).

```ts
// Before
const broadcast = origin.createBroadcast(path);
broadcast.createTrack("catalog.json");
broadcast.announce({ cost: 5n });
broadcast.unannounce();

const dynamic = origin.dynamic(prefix);
for await (const request of dynamic.requested()) request.accept(held);

// After
const route = origin.route(path, { hidden: true, cost: 5n });
route.broadcast.createTrack("catalog.json");
route.announce();
route.withdraw();

const claim = origin.claim(prefix);
for await (const request of claim.requested()) request.serve(held);
```

Drop the separate `announce()` call when nothing needs filling first: `origin.route(path)` is already visible.

### Announcements are a listing ([#7678](https://github.com/moq-dev/moq/pull/7678), [#9151](https://github.com/moq-dev/moq/pull/9151))

`Announce.Consumer` yields `Announce.Event`, which is `{ kind: "present" | "absent" } & Announce.Announce` (`prefix`, `route: Origin.RouteInfo`). `Announce.Update`, `Announce.Kind`, and `Announce.isActive` are gone, and so is `captures`: derive what it held from `prefix`.
Map `"announced"` to `"present"` and `"retracted"` to `"absent"`, and drop `"updated"` branches: a route's cost changing is not reported, and another publisher instance taking a path over keeps it present. To move to each new instance's broadcast, hold `origin.follow(path)` and read its `active`.
`announced(prefix?, options?)` lists only paths at or under `prefix`; pass `{ covering: true }` to also list a claim above it, as routing does. `Announce.Consumer.close()` takes no error and releases only that handle. The new `synced` getter turns true once the initial listing has arrived.

```ts
// Before
for await (const update of origin.announced(Path.Pattern.subtree(prefix))) {
	if (Announce.isActive(update.kind)) watch(update.prefix);
	else unwatch(update.prefix);
}
// After
for await (const event of origin.announced(prefix)) {
	if (event.kind === "present") watch(event.prefix);
	else unwatch(event.prefix);
}
```

### `follow(path)` replaces `request(path, { announced: true })`, and `broadcasts()` is gone ([#7173](https://github.com/moq-dev/moq/pull/7173), [#7476](https://github.com/moq-dev/moq/pull/7476))

`RequestOptions.announced` is removed: replace `request(path, { announced: true })` with `follow(path)`, which returns an `Origin.Following`.
An unpinned `follow(path)` stays open across publisher instances: its `active` moves to each new instance's broadcast and clears between them, instead of ending with `Unroutable`. Read `active` reactively and close the follower when done, or use `request(path)` to stay on one instance. A follower needs discovery: a session without it never serves one.
`Origin.Requesting.unroutable` is gone ([#6470](https://github.com/moq-dev/moq/pull/6470)): follow `active` for what serves the path and `closed` for a refusal, or `await request.broadcast()`, which resolves with the broadcast or rejects with why none came ([#8953](https://github.com/moq-dev/moq/pull/8953)). The request still owns the broadcast, so close it when done.
`Origin.Producer` and `Origin.Consumer` drop `broadcasts(scope)`; iterate `announced(prefix)` instead.

```ts
for await (const event of origin.announced(prefix)) {
	if (event.kind === "present") { ... }
}
```

### Discovery follows what something watches, and `discovery` is gone

A `consume` origin stays empty until a reader watches it with `announced(prefix)`, `request(path)`, or `follow(path)`; the session then asks the relay about those prefixes only.
`request(path)` owns the discovery of its path until closed, so it finds a broadcast the relay serves with nothing else watching first, and retries as the routes covering the path change.
It fails `Unroutable` once at least one session is attached and every session's discovery has synced without a route for it; with no session attached, such as between reconnects, it waits. Drop any `announced()` stream held only so a request could resolve.
The `discovery` option on `connect`, `accept`, and `Connection`, and `Established.discovery`, are removed; passing the option throws a `TypeError`.
Drop the option.

### Routes carry an identity ([#4942](https://github.com/moq-dev/moq/pull/4942), [#7489](https://github.com/moq-dev/moq/pull/7489), [#9720](https://github.com/moq-dev/moq/pull/9720))

Every route carries an `Identity`: non-empty text naming one continuous run of group starts at its path. Every route mints a random one and keeps it across `withdraw()` and `announce()`, so most publishers set nothing.
A publisher that continues its group starts across restarts names a stable one with `origin.route(path, { identity: { id: Identity.parse(text), epoch } })`, raising `epoch` on each run.
Read `RouteInfo.identity` and `Broadcast.Consumer.identity`, and print one with `Identity.text(identity)`; pin a request or follower to one with `request(path, { identity })` or `follow(path, { identity })`. Only moq-lite-07 carries an identity; moq-lite-06 and moq-transport mint one per announcement.

### Route cost is a `bigint` ([#4661](https://github.com/moq-dev/moq/pull/4661))

`Origin.Cost` is one `bigint` instead of separate `warm` and `cold` numbers, read from `RouteInfo.cost` and set with `RouteOptions.cost` or `setCost`. Pass one value, such as `cost: 10n`, and `0n` for `Cost.zero`.

### Paths take prefixes, not patterns ([#9800](https://github.com/moq-dev/moq/pull/9800), [#9251](https://github.com/moq-dev/moq/pull/9251))

`@moq/net` no longer depends on `@moq/pattern`. `Path.Pattern`, `Path.Patterns`, `Path.Segment`, `Path.Specificity`, `Path.compareSpecificity`, and `Path.InvalidPattern` are gone; `Path.Prefix`, `Path.Prefixes`, and `Path.InvalidPrefix` replace them, also exported from the new `@moq/net/prefix` entrypoint with `escape`, `unescape`, and `parts`. Retired packages below maps the rest of `@moq/pattern`.

- `announced(scope?: Path.Pattern)` on `Connection`, `Origin.Producer`, and `Origin.Consumer` is `announced(prefix?: Path.Valid)`: `announced(Path.Pattern.subtree(p))` becomes `announced(p)`. A shape a prefix cannot express, such as `*/camera`, lists the enclosing prefix and filters locally.
- `Origin.Producer.scope(root, patterns)` takes `Path.Prefixes`: build `new Path.Patterns([Path.Pattern.subtree("foo")])` as `Path.Prefixes.parse(["foo"])`, and `Path.Pattern.all()` as `Path.Prefixes.all()`.
- `route`, `claim`, `request`, `follow`, and `announced` throw on a path holding `*` or more than 32 segments, and a peer's announcement of such a path is skipped.

### One strict path spelling ([#6648](https://github.com/moq-dev/moq/pull/6648), [#7037](https://github.com/moq-dev/moq/pull/7037), [#8962](https://github.com/moq-dev/moq/pull/8962))

`Path.from` throws on a component with a leading, trailing, or doubled `/` instead of collapsing it, and on a `\` that escapes neither `\` nor `/`. `Path.normalizeRelative` throws on an empty segment or a lone `\` instead of collapsing it; `Path.resolve` throws and `Path.tryResolve` returns `undefined` on a stranded escape. A path off the wire with such a segment closes the session.
`Path.encode` and `Path.decode` are gone: build paths with `Path.from`, which joins components, where an empty component is the root.
A `\/` in a path is part of its segment, not a separator. Split a path with `Path.parts`, read a segment's content with `Path.unescape`, and spell one with `Path.escape`. `Path.head(path, n)` is new.

```ts
// Before
Path.from(`${prefix}/cam`);
Path.from("room/");
// After
Path.from(prefix, "cam");
Path.from("room");
```

### Paths fit moq-transport's 4096-byte namespace ([#6927](https://github.com/moq-dev/moq/pull/6927), [#9969](https://github.com/moq-dev/moq/pull/9969))

A broadcast path holds at most 4096 bytes, moq-transport's namespace limit, and 32 segments, so every path fits every wire. `Path.from`, `Path.join`, and `Path.resolve` throw on a longer one, `Path.tryResolve` returns `undefined`, and the new `Path.tryJoin` returns `undefined` where `join` throws. `Path.MAX_PARTS` is gone; keep paths within both limits.
A moq-transport namespace whose escaped path would exceed 4096 bytes is refused when decoded, and a SUBSCRIBE, TRACK\_STATUS, or PUBLISH whose namespace and track name exceed 4096 bytes together fails that request instead of being sent.

### Published names refuse navigation segments

Broadcast creation and route publication now refuse literal `.` and `..` segments, including segments in the producer's root.
Resolve relative references before publishing, or rename broadcasts that used these segments.
Relative references and subscription paths retain their semantics.

### Groups are keyed by their start and created from their first frame ([#9027](https://github.com/moq-dev/moq/pull/9027), [#9848](https://github.com/moq-dev/moq/pull/9848), [#7681](https://github.com/moq-dev/moq/pull/7681), [#9961](https://github.com/moq-dev/moq/pull/9961), [#10112](https://github.com/moq-dev/moq/pull/10112))

A group's key is its start: the first frame's timestamp in the track's timescale, or a key of your choosing on an untimed track. Keys are `bigint` and sparse, so never count groups by subtracting keys. `Group.Producer`/`Consumer.sequence` and `Group.Info.sequence` are `start`; `Track.Position.group` (was `Track.Location.group`), the `group` of `Ordered.readFrame()`, and `Track.Consumer.fetchGroup(key)` are `bigint`.
A group is created with its first frame: `appendGroup()` followed by a write is `appendGroup(frame)`, which returns the `Group.Producer` for the rest of the frames, and `appendFrame(info)` streams a large first frame instead. On an untimed track every frame's timestamp is `Time.Timestamp.unscaled(key)` at its group's key.
`appendGroup` refuses a start at or before a group the track holds with `TimestampMismatch`, and records every key between it and the previous append as skipped.
`writeGroup(new Group.Producer(n))`, which placed a group out of order, is `track.requests().createGroup(frame)` (or `createFrame(info)`), which places a group at any key, replacing a group that holds it. Keep that `Track.Requests` handle open while you may still create groups below the newest: once its last handle closes, every key below the newest group that was never produced is skipped. Say on it which keys will never hold a group with `skipGroups(start, end)`, or that a held group is lost with `dropGroups(start, end)`.
The same broadcast, track, and group start always carry the same content: a publisher that restarts keeps its starts moving forward or publishes under a new identity or name.

```ts
// Before
const group = track.appendGroup();
group.writeFrame({ payload, timestamp });
group.close();

const late = new Group.Producer(5);
track.writeGroup(late);

// After
const group = track.appendGroup({ payload, timestamp });
group.finish();

const requests = track.requests();
const late = requests.createGroup({ payload, timestamp: earlier });
```

Write literals with an `n` and compare bigints with `===` against another bigint: `5n === 5` is `false`. `Math.min`/`Math.max` refuse a bigint and `JSON.stringify` throws on one. Frame indices stay `number`.

### One lifecycle vocabulary ([#6750](https://github.com/moq-dev/moq/pull/6750), [#8276](https://github.com/moq-dev/moq/pull/8276), [#10112](https://github.com/moq-dev/moq/pull/10112), [#10616](https://github.com/moq-dev/moq/pull/10616))

`Group.Producer.close(abort?)` and `Track.Producer.close(abort?)` split by meaning.
On a group, `finish()` is terminal and returns a `Group.Finished`; `abort()` takes no error and gives the copy up for now (its readers end with `StreamCode.Cancel`), `skip()` declares it never produced (its readers end with `StreamCode.Skip`), and either is a no-op after `finish()`.

On a track, `finish()` declares the end and returns a `Track.Finished`, whose `requests()` can still create a late group below it, so groups below the end stay writable; then call `close()` to release the producer. A track has no `abort(err)`: `close()` without a declared end stops it, and its readers end with a `StreamCode.Cancel` stream error. Neither `Track.Producer` nor `Track.Finished` passes an error of yours to readers.

`Track.Producer.finishAt(end)` takes a `Track.Position` (`{ group, frame }`), the first position never produced, instead of a sequence number.
`Group.Consumer.close()` takes no error and releases only that handle.
The last `Broadcast.Consumer.close()` no longer closes a produced broadcast; only its producer's `close()` does. A broadcast created on an origin closes when a new route supersedes it at its path, or when the origin or scope that created it closes, even while a consumer handle holds it. Tracks already subscribed keep serving until they end.
`Track.Producer.closed` and `Track.Demand.closed` settle once the outcome is final: `null` when the declared end is reached with every group below it finished, even while the producer stays open, or the error that ended the track.
After a local `close()` of a session, received tracks and their unfinished groups end with a `SessionCode.Cancel` session error, as on a remote close, instead of cleanly ([#7081](https://github.com/moq-dev/moq/pull/7081)).

```ts
// Before
group.close();
group.close(err);
track.close();
track.close(err);
// After
group.finish();
group.abort();
track.finish();
track.close();
track.close(); // without finish(): readers end with StreamCode.Cancel
```

### Broadcast `close` takes no abort reason ([#4152](https://github.com/moq-dev/moq/pull/4152))

`Broadcast.Producer.close(abort)` and `Broadcast.Consumer.close(abort)` lose the parameter, and `closed` is a `GetPromise<null>`.
Call `close()` with no argument.

### A track is timed or untimed ([#4968](https://github.com/moq-dev/moq/pull/4968), [#9969](https://github.com/moq-dev/moq/pull/9969))

`Track.Info.timescale` is `Time.Timescale | null`, and a track created without one is untimed: 0.4 defaulted to milliseconds. Declare a timescale, such as `{ timescale: Time.Timescale.MILLI }`, on every track you stamp. `Track.infoDefaults()` is gone: pass the init to `createTrack` and read the resolved `info()`. A received `Track.Info` uses `null` for an absent `timescale`, `maxAge`, or refresh field.
Every frame still carries a `Time.Timestamp`. On an untimed track it is `Time.Timestamp.unscaled(key)` at its group's key, whose `scale` is `undefined` and whose `value` is the key; `as`, `asMillis`, and `asMicros` throw on it. `Timestamp.unscaled` throws a `RangeError` past `Number.MAX_SAFE_INTEGER`. A write whose timedness does not match its track throws `Errors.TimestampMismatch`.

### Authored tracks default to a zero `maxAge` ([#7729](https://github.com/moq-dev/moq/pull/7729), [#4242](https://github.com/moq-dev/moq/pull/4242), [#10607](https://github.com/moq-dev/moq/pull/10607))

`Broadcast.Producer.createTrack(name, info)` and `new Track.Producer(name, info)` take a `Track.InfoInit`. `Track.Producer.accept(info)` is gone: pass the info to the constructor instead of chaining `new Track.Producer(name).accept(info)`. `new Track.Producer(name, info)` requires `info` ([#10786](https://github.com/moq-dev/moq/pull/10786)): pass the track's `Track.InfoInit`, or `{}` for the defaults. The defaults are untimed with a zero `maxAge`, as the notes above and below describe.

An omitted `maxAge` is now zero instead of 5 seconds, and `Track.DEFAULT_MAX_AGE_MS` is gone: a superseded group is stale as soon as its successor arrives, so readers get only the live edge. The newest group never goes stale, so a track that writes one snapshot stays readable to a late joiner.
`maxAge` is a `Clock.Duration | null`: pass `null` for no publisher limit, or a window. A track whose readers reach back for superseded groups (a live range's `max`, a fetch, a range from a time, or a bounded range) sets it when it creates the track: a superseded group past it is refused as `StreamCode.Old`. A received `Track.Info` reports `maxAge: null` for none and serves onward unchanged.

```ts
// Before: 5 s by default
broadcast.createTrack("history");
// After
broadcast.createTrack("history", { timescale: Time.Timescale.MILLI, maxAge: Clock.Duration.secs(5) });
```

### Frames are bytes you encode ([#5070](https://github.com/moq-dev/moq/pull/5070), [#10682](https://github.com/moq-dev/moq/pull/10682))

`Group.Producer` and `Track.Producer` drop `writeString`, `writeJson`, and `writeBool`, and `Group.Consumer` and `Track.Ordered` drop `readBool`.

They drop `readJson()` and `readString()` too, and the `@moq/net/zod` entrypoint (`read`, `write`) is gone with its `zod` and `@zod/mini` peer dependencies. Read with `readFrame()` and decode the payload yourself, parsing it with your own schema: `JSON.parse(new TextDecoder().decode(frame.payload))`.

Encode the payload yourself and write it as a frame with an explicit timestamp: a time on a timed track, `Time.Timestamp.unscaled(key)` on an untimed one. Read a boolean as `(await readFrame())?.payload[0] === 1`.

```ts
track.writeFrame({ payload: new TextEncoder().encode(JSON.stringify(value)), timestamp });
```

### A replacement track owns its start ([#5068](https://github.com/moq-dev/moq/pull/5068))

`Broadcast.Producer.insertTrack` is removed; create the track with `broadcast.createTrack(name, info)`, which returns `undefined` instead of throwing while a live track holds the name, and answers a queued request for it. A replacement track remembers nothing of an earlier producer of the name: keep its group starts moving forward.

### Track demand is read through `demand()` ([#5930](https://github.com/moq-dev/moq/pull/5930), [#9054](https://github.com/moq-dev/moq/pull/9054))

`Track.Producer.used` and `unused()` are gone. `producer.demand()` returns a `Track.Demand`: `wanted` is a `Getter<boolean>`, true while anyone subscribes, `refresh` a `Getter<boolean>`, true while a reader asks for a new group, and `closed` settles with the track. Watch `demand().wanted` where you watched `used`, and wait for it to turn false where you awaited `unused()`.
`Track.Info.refresh` (`{ ratio, interval }`, set through `Track.InfoInit.refresh`) opts a track in to new groups on request: a live join asks for one when the newest group outgrows `ratio` times its first frame, and `subscriber.refresh()` asks on demand. A publisher appends a group while `demand().refresh` is true.

```ts
// Before
await producer.unused();
// After
const demand = producer.demand();
while (demand.wanted.peek() && demand.closed.peek() === undefined) {
	await Signals.Signal.race(demand.wanted, demand.closed);
}
```

### Priorities are signed ([#6142](https://github.com/moq-dev/moq/pull/6142))

`Track.Info.priority`, `Track.Range.priority`, and `FetchGroupOptions.priority` take `-128..=127`, higher first, and 0 is the unset midpoint; anything outside throws a `RangeError`.
The track's default was 127, the midpoint, and the subscription's was 0, the least urgent; both are 0 now.
To keep a value's moq-lite byte, subtract 128 from it: 255 becomes 127, 128 becomes 0, and 0 becomes -128.

### Track and group reader API ([#8929](https://github.com/moq-dev/moq/pull/8929), [#7411](https://github.com/moq-dev/moq/pull/7411), [#9027](https://github.com/moq-dev/moq/pull/9027), [#8296](https://github.com/moq-dev/moq/pull/8296))

- `Group.Consumer.readFrameSequence()` and `tryReadFrameSequence()` are `readFrameIndex()` and `tryReadFrameIndex()`, returning `index` where they returned `sequence`.
- `Group.Producer.isClosed` and `Group.Consumer.isClosed` are gone: use `group.closed.peek() !== undefined`, and `done` to ask whether a consumer has anything left to read.
- `Group.MAX_GROUP_CACHE_BYTES` and `Group.MAX_GROUP_FRAMES` are gone: a group retains a 32 MiB live tail without limiting its frame count, and a reader that falls behind the tail fails with `StreamCode.Evicted`. A plain frame no longer throws `FrameTooLarge`.
- `Track.Request` is no longer exported; nothing public returned one.
- `Track.Consumer.info(options?)` accepts `{ signal }` to stop waiting.

### Durations are `Clock.Duration` ([#5706](https://github.com/moq-dev/moq/pull/5706), [#8295](https://github.com/moq-dev/moq/pull/8295))

`Time.Nano`, `Time.Micro`, `Time.Milli`, and `Time.Second` are gone. Every duration `@moq/net` takes or reports (`Track.Info.maxAge`, a live range's `min` and `max`, `Connection.Backoff`, `WebSocketProps.delay`, `Handover.handover`, `Probe.rtt`, `Stats.rtt`) is a `Clock.Duration`, and every monotonic time a `Clock.Instant`, from `@moq/clock`, which `@moq/net` re-exports as `Clock`. Frame timestamps stay `Time.Timestamp`.

| 0.4 | 0.22 |
| --- | --- |
| `Time.Milli(5)`, `x as Time.Milli` | `Clock.Duration.millis(5)` (also `micros`, `secs`, `nanos`) |
| `d` read as a number | `d.asMillis()` (or another unit) |
| `a < b`, `a === b` | `a.lt(b)`, `a.eq(b)` |
| `Time.Milli.zero` | `Clock.Duration.ZERO`, tested with `d.isZero()` |

A duration never converts to a number implicitly and refuses `JSON.stringify` and `postMessage`: send a number in an explicit unit. Negative or non-finite values throw.

### A subscription asks for `ranges` ([#6949](https://github.com/moq-dev/moq/pull/6949), [#9316](https://github.com/moq-dev/moq/pull/9316), [#9409](https://github.com/moq-dev/moq/pull/9409), [#9719](https://github.com/moq-dev/moq/pull/9719))

`Track.Subscription` is `{ ranges?: Track.Range[] }`. Its `maxAge`, `groups`, and `priority` are gone, and passing `maxAge`, `maxDelay`, `delay`, `groups`, `priority`, or `order` throws a `TypeError`.
A `Track.Range` is `{ start?, end?, priority?, order? }`. `start` is a time (a `bigint` in the track's timescale, the group containing it), `{ live: { min, max } }` for a live join, or omitted for the oldest group the publisher holds. `end` is a time whose group is included, or omitted to follow the live edge. `priority` (`-128..=127`, default 0) and `order` (`"descending"` by default, or `"ascending"`) are per range.
A live join (`Track.Live`) starts `min` behind the live edge (`Clock.Duration.ZERO` for the latest group, `null` to reach back past every group), and a superseded group it reaches stays deliverable for `max`, by media time or wall clock: omitted is zero, `null` leaves only the publisher's `Track.Info.maxAge`. Only a live join goes stale; time and oldest starts are history, delivered in full.
`subscribe()` with no options, or `Track.Subscription.default()`, is one live join at the latest group with a zero `max`, the same as 0.4's default.

| 0.4 | 0.22 |
| --- | --- |
| `{}` | `{}` or `Track.Subscription.default()` |
| `{ maxAge: Milli(d) }` | `{ ranges: [{ start: { live: { min: null, max: Clock.Duration.millis(d) } } }] }` |
| `{ groups: { start: { included: a } } }` | `{ ranges: [{ start: a }] }`, `a` now a group start |
| `{ groups: { end: { excluded: b } } }` | `{ ranges: [{ start: { live: { min: Clock.Duration.ZERO } }, end: last }] }`, `last` the last wanted group's start; `excluded: 0n` selected nothing, so drop that subscription |
| `{ priority: p }` (`0..=255`) | `{ ranges: [{ start: { live: { min: Clock.Duration.ZERO } }, priority: p - 128 }] }` |

A range with a start time, or with no start at all, asks for history: its groups never go stale, unlike a live join's `max`. To keep a live subscription's age budget above a floor, use a live join (with any `end`) and skip groups below the floor in your read loop.

A reader reads only its own ranges, whatever another subscriber widens the request to. Change them with `update({ ranges })`, which replaces every range. moq-lite before 07 and moq-transport carry one priority and order per subscription, the most urgent range's, and send a live join as an omitted start under the widest `max`.

### `setGroups` and `withGroups` are gone ([#6138](https://github.com/moq-dev/moq/pull/6138), [#10682](https://github.com/moq-dev/moq/pull/10682))

`Track.Subscriber` and `Track.Ordered` drop `setGroups(groups)` and `withGroups(groups)`, and `Track.Bound` and `Track.Groups` are gone. Put the groups you want in the subscription's `ranges`, with `subscribe({ ranges })` or `update({ ranges })`, or skip groups below a floor in your read loop by checking `group.start`.

### Track readers follow `largest()` instead of reading `latest()` and `final()` ([#5725](https://github.com/moq-dev/moq/pull/5725), [#6470](https://github.com/moq-dev/moq/pull/6470), [#8929](https://github.com/moq-dev/moq/pull/8929))

`latest()` and `final()` on `Track.Subscriber` and `Track.Ordered` are gone, and `Subscriber.largest()` is no longer a synchronous snapshot. Await `largest()`, which resolves to a `Track.Position` (was `Track.Location`, same `group` and `frame` fields, `group` now a `bigint`): the current location at once, then each newer one, and `undefined` once the track ends. A new group raises it at frame 0 before any frame lands.
`finished()` resolves to the track's exclusive end as a `Track.Position` instead of a sequence number; await it where you read `final()`.
`Track.Subscriber.tryRecvGroup()` is gone: use `recvGroup()`, or `ordered().tryNextGroup()` for a non-blocking read in key order.

### Bounded reads end ([#6949](https://github.com/moq-dev/moq/pull/6949))

A `recvGroup` or `nextGroup` whose ranges all end now returns `undefined` once every group in them was handed out, dropped, skipped as stale, or will never arrive. The track goes on: replacing the ranges with `update` reads on from the same subscriber.

A loop that read a bounded range until a timeout now ends on its own; one that waited for more groups past the end of its ranges must widen them first.

### An arrival read serves held groups newest first ([#9529](https://github.com/moq-dev/moq/pull/9529))

When a `Track.Subscriber` holds several groups at once, a backlog or a replayed cache, `recvGroup()` now returns them in the subscription's group order, newest first by default, where 0.4 returned them lowest first. A reader that keeps up sees no change. To keep oldest first, ask `order: "ascending"` on the range, or read through `ordered()`.

```ts
track.subscribe({ ranges: [{ start: { live: { min: null, max: budget } }, order: "ascending" }] });
```

### Ordered subscriptions wait for owed groups

An ordered reader on a subscribed track now waits at a missing group while the feed may still deliver it, up to its live range's `max` by media time or wall clock. Local tracks still skip gaps, and the default zero `max` waits for nothing.
With `max: null` there is no subscriber deadline. Use a finite budget for bounded waiting: a moq-transport SUBSCRIBE signals no gaps, so an unlimited wait can last until the track ends. The publisher's `Track.Info.maxAge` still bounds the budget.

### A dropped or cut group ends its reader with an error ([#6143](https://github.com/moq-dev/moq/pull/6143), [#9847](https://github.com/moq-dev/moq/pull/9847))

A group the publisher cut, or named dropped, after a `Track.Subscriber` saw it is now handed out by `recvGroup`, and its reads reject with the publisher's `StreamError`; before, it was skipped or ended cleanly. A group already held rejects the same way when the drop lands, even while its stream is still arriving. On lite-05 and lite-06 the code is always `StreamCode.Old`.
Treat a rejected group read as the loss of that group and keep reading the track. `Ordered.readFrame()` reads past a group that failed for any reason, a publisher's abort included, where it used to end the track with that error; read with `Ordered.nextItem()` to see each loss as a `{ kind: "gap" }` item.

### An expired group fails with `Old` even when drained ([#5944](https://github.com/moq-dev/moq/pull/5944))

A reader parked at the end of an unfinished group whose live range's `max` gives up now rejects with a `StreamError` of code `StreamCode.Old`, even after reading every frame, where `readFrame()` used to resolve `undefined`. Handle it like any other skipped group.

### Superseded groups age by wall clock too ([#5548](https://github.com/moq-dev/moq/pull/5548))

A superseded group is stale once its successor arrived a full live `max` ago, as well as by media time.
Untimed tracks are no longer exempt: with the default zero `max`, an untimed subscriber starts at the latest group and skips each superseded one.
Give it a budget to replay or tolerate reordering.

```ts
const sub = track.subscribe({ ranges: [{ start: { live: { min: null, max: Clock.Duration.secs(1) } } }] });
```

### A frameless group is not a successor ([#6111](https://github.com/moq-dev/moq/pull/6111))

A group followed by a frameless one is judged stale against the next group that has a frame, where the frameless group used to count.

### A timed track refuses a group that rewinds ([#5803](https://github.com/moq-dev/moq/pull/5803))

A local write whose first frame starts before a lower group's, or after a higher one's, throws `TimestampMismatch`, and so does a frame whose timestamp is below its group's previous frame. A group received over moq-lite-07 or moq-transport is checked the same way; a moq-transport group's time is its Group ID.
A track received over moq-lite-05/06 arrives untimed (`Track.Info.timescale` is `null`), timed tracks included, so its frames carry `Time.Timestamp.unscaled(key)` at their group's key and nothing about it is checked. See [the upgrade guide](https://github.com/moq-dev/moq/blob/main/doc/setup/upgrade.md) for what that means on the wire.
A publisher whose timeline restarts publishes a new broadcast instead.

### A timestamp out of range at the track's timescale is a `TimestampMismatch` ([#7702](https://github.com/moq-dev/moq/pull/7702))

A frame or datagram whose timestamp leaves the safe range once converted to the track's timescale is refused at the write with `Errors.TimestampMismatch`, as Rust refuses it, rather than with a `RangeError` when it is encoded.
Catch `Errors.TimestampMismatch` where you caught that `RangeError`.

### A timestamp finer than the track's timescale is rounded down ([#7702](https://github.com/moq-dev/moq/pull/7702))

A timestamp that is fractional at the track's timescale, such as 1500µs on a millisecond track or a fractional `Timestamp.now()`, now goes out rounded down instead of to the nearest unit: 1500µs is 1 ms, not 2. Rust's `Timestamp::convert` and `track::Info::rescale` already round down, and `Track.rescale` does too.
Write timestamps at the track's own scale where the exact value matters.

### Track requests wait for their answer instead of timing out

A subscription, `info()`, or `fetchGroup()` the publisher hasn't answered no longer fails with `StreamCode.ControlTimeout` after ten seconds, since the publisher's application may hold its answer, as Rust allows. It waits until the last subscriber closes, the fetch's `signal` aborts, the broadcast or session closes, or the publisher refuses it.
Waiting for stream credit also lasts until cancellation. To give up sooner, close the subscriber or abort the fetch on a timer of your own. `info({ signal })` accepts the same cancellation signal. Announcement discovery keeps waiting while it is wanted; IETF advertisements retain their answer budget.

### Datagrams are their own track kind ([#7846](https://github.com/moq-dev/moq/pull/7846), [#9965](https://github.com/moq-dev/moq/pull/9965))

A stream track no longer carries datagrams. Create a datagram track with `broadcast.createDatagrams(name, info)`, which returns a `Datagram.Producer`, or `undefined` while a live datagram track holds the name, and read one with `broadcast.datagrams(name)`. Datagrams are keyed by timestamp and have no sequence: the same timestamp always carries the same payload, so give each new datagram a fresh one.

| 0.4 | 0.22 |
| --- | --- |
| `track.appendDatagram(timestamp, payload)` (returned a sequence) | `datagrams.write({ timestamp, payload })` |
| `track.insertDatagram(sequence, timestamp, payload)` | `datagrams.write({ timestamp, payload })` |
| `subscriber.recvDatagram()`, `ordered.recvDatagram()` | `broadcast.datagrams(name).recv()` |
| `Track.Datagram { sequence, timestamp, payload }` | `Datagram.Datagram { timestamp, payload }` |

```ts
// Before
const track = broadcast.createTrack("telemetry");
track.appendDatagram(Time.Timestamp.fromMillis(Date.now()), payload);

// After
const datagrams = broadcast.createDatagrams("telemetry", { timescale: Time.Timescale.MILLI });
datagrams?.write({ timestamp: Time.Timestamp.fromMillis(Date.now()), payload });
```

A stream track and a datagram track may share a name. Datagram consumers start live, have only a priority (`setPriority`), and have no range, order, fetch, or cache, so a range never filters them. `finish()` drains existing readers, and `close()` without it ends them at once with a `StreamCode.Cancel` stream error; a datagram producer has no `abort(error)`. Close consumers when done. A datagram consumer binds to the broadcast's serving source when opened and does not move to a replacement route.
moq-lite-05/06 keep their datagram format and carry both kinds of a name on one SUBSCRIBE, so create a datagram track before or with its same-name stream track there. moq-lite-01 to 04 refuse datagram requests. A datagram received over moq-lite-05/06 arrives untimed, keyed by its sequence; see below for moq-transport.

### moq-transport datagram tracks

Datagram tracks now work over moq-transport using SUBSCRIBE and OBJECT\_DATAGRAM. A datagram goes out with its timestamp's value as the Group ID and Object ID zero; one received from moq-transport is keyed by its Group ID, in the track's timescale when the peer reports one and untimed otherwise. One upstream subscription serves both kinds of a name, including through relays, except that a moq-transport publisher whose broadcast holds both kinds of one name answers it with the stream track alone: give the datagram track its own name when moq-transport readers need both. Stream and datagram consumers keep only their requested kind; nonzero Object IDs are dropped by datagram consumers. No application API changes are required beyond "Datagrams are their own track kind".

### Connections resolve a `Connection.Session` ([#8296](https://github.com/moq-dev/moq/pull/8296), [#8953](https://github.com/moq-dev/moq/pull/8953), [#8954](https://github.com/moq-dev/moq/pull/8954), [#6756](https://github.com/moq-dev/moq/pull/6756), [#8265](https://github.com/moq-dev/moq/pull/8265), [#6669](https://github.com/moq-dev/moq/pull/6669), [#8478](https://github.com/moq-dev/moq/pull/8478), [#9038](https://github.com/moq-dev/moq/pull/9038))

`Connection.Established` is `Connection.Session`, which `Connection.connect` and `Connection.accept` resolve. Its `close()` returns a promise, `closed` is a `GetPromise`, and `discovery` is gone.

| 0.4 | 0.22 |
| --- | --- |
| `new Connection({ delay: { ... } })` | `new Connection({ backoff: { ... } })` |
| `Connection.Goaway` (the `goaway` option's type) | `Connection.Handover`; `Connection.Goaway` is now the received GOAWAY |
| `linger` option | removed: a shared connection closes 2 s after its last handle leaves |
| `connection.bandwidth` | `connection.allocator` |

`Connection.Backoff` fields are `Clock.Duration`s with new meanings: `timeout` defaults to `null`, no limit, and `0` now gives up at the first failure where it meant unlimited, so migrate `timeout: 0` to `null`. `max: null` leaves the delay uncapped and `0` retries at once. `healthy` (default 1 s) is how long a session must stay up to reset the delay. A negative or non-finite value throws `RangeError`, and a shared connection given `backoff` throws.
A connection whose first walk reaches no session now ends with that error instead of retrying: restart it yourself if the relay may not be up yet. Once connected, every failure retries with backoff. `status` reads `connected` only once the peer accepts the session's credential, not when the transport handshake finishes.

### `webtransport.protocols` is `versions` ([#5979](https://github.com/moq-dev/moq/pull/5979), [#10595](https://github.com/moq-dev/moq/pull/10595))

Move the list to the top-level `versions` of `connect` or `Connection`, spelled as version names: `moq-transport-22`, not the ALPN `moqt-22`; lite names are unchanged.
It now applies to the WebSocket fallback too, so list every fallback you still want, such as `versions: ["moq-lite-07", "moq-lite-06"]`. With no list, every supported version but `moq-transport-23` is offered, preferring moq-lite-07.
Passing `webtransport.protocols` or `websocket.protocols` throws a `TypeError`; move either to `versions`.

`Connection.accept`'s `version?: number` is `versions?: readonly string[]`, spelled the same way (`["moq-lite-07"]`); it also refuses an ALPN-pinned session outside the list.

### moq-transport drafts 14 through 17, 19, and 21 are removed ([#6753](https://github.com/moq-dev/moq/pull/6753), [#6754](https://github.com/moq-dev/moq/pull/6754))

Peers must speak moq-transport draft 18, 20, or 22 (or 23 when named), or moq-lite; see [the upgrade guide](https://github.com/moq-dev/moq/blob/main/doc/setup/upgrade.md) for the rollout. A `versions` list naming a removed draft (`"moq-transport-14"`) throws `TypeError: unsupported version`, and so does the unpublished `"moq-lite-07-wip"`. Draft 23 is offered only when named (`"moq-transport-23"`). The moql SETUP (no ALPN, or `moql`) negotiates only moq-lite versions.

### WebSocket receive windows match Rust

The fallback now grants 4 MiB per connection and 4 MiB per stream, up from 1 MiB and 256 KiB. Set `websocket.receiveWindow` and `websocket.streamReceiveWindow` in connection options to tune these byte budgets or retain the old limits. Both accept positive safe integers, like `websocket.maxStreams`. `@moq/qmux`'s standalone defaults are unchanged.

### `Error` is `Errors`, and codes changed ([#9969](https://github.com/moq-dev/moq/pull/9969), [#8955](https://github.com/moq-dev/moq/pull/8955), [#6612](https://github.com/moq-dev/moq/pull/6612), [#9848](https://github.com/moq-dev/moq/pull/9848))

The `Error` namespace is `Errors`: `Moq.Error.Stream` is `Moq.Errors.Stream`, and likewise for `Session`, `NotFound`, `ProtocolViolation`, `RefusedRedirect`, `TooFarBehind`, `FrameTooLarge`, `GroupTooLarge`, and `StreamOptions`.
`SessionCode(code)` and `StreamCode(code)`, which took the raw wire code (64 and up), are `SessionCode.app(code)` and `StreamCode.app(code)`, which take the application's own code from 0 to 65535 and send it as `64 + code`: subtract 64 from what you passed.
`SessionCode.KeyValueFormatting` and `StreamCode.NoCapacity` are gone: compare a code from an older peer against its number. A relay refusing an expired token now closes with `SessionCode.Expired` and a malformed one with `SessionCode.MalformedAuthToken`, where it used `Unauthorized`; treat all three as refusals. A request a publisher cannot serve resets with `StreamCode.NotSupported` (the number `NoCapacity` had). New codes: `SessionCode.TooManyRequests`, `Unsupported`; `StreamCode.Skip`, `TimestampMismatch`, `Unauthorized`, `Unroutable`, `WrongSize`. Rather than matching codes, ask `Errors.retry(err)`, which returns `Errors.Retry.Never`, `Same`, or `Reroute`.

```ts
// Before
if (err instanceof Moq.Error.Stream) retry(err.code);
request.reject(new Moq.Error.Stream(Moq.StreamCode(64 + 7)));
// After
if (err instanceof Moq.Errors.Stream) retry(err.code);
request.reject(new Moq.Errors.Stream(Moq.StreamCode.app(7)));
```

### Names say one thing ([#6751](https://github.com/moq-dev/moq/pull/6751), [#6781](https://github.com/moq-dev/moq/pull/6781))

`Bandwidth.Reservation.grant` is `rate`, and a connection's `bandwidth` allocator is `allocator`, mirroring Rust's `Session::allocator()`. An unwatched reservation reports its would-be share rather than `undefined`; `undefined` now means only that there is no estimate, so check the track's `demand().wanted` to hold while unwatched. `Bandwidth.Demand` is gone: `Allocator.reserve` takes the track's `Track.Demand` from `producer.demand()`.

### `Varint` keeps only QUIC varints ([#8929](https://github.com/moq-dev/moq/pull/8929))

`Varint` exports only `encode`, `decode`, and `decodeBigInt`. `Varint.size(v)` is `Varint.encode(v).length`. `MAX_U6`, `MAX_U14`, `MAX_U30`, and `MAX_U53` are gone: inline the constants (`MAX_U53` is `Number.MAX_SAFE_INTEGER`). `encodeTo`, `encodeLeadingOnes`, `encodeLeadingOnesTo`, `decodeLeadingOnes`, and `sizeLeadingOnes` were moq-transport wire internals and have no public replacement.

### Explicit starts keep their prefix over moq-transport

A range with an explicit start keeps it when the subscription's answer arrives after its first data. moq-transport publishers honor an explicit start on every supported draft instead of silently joining at the live edge, and the groups below the answer's Largest Object come from one range FETCH. A SUBSCRIBE without a filter still joins live. There is no API change.

### Past group ranges work over moq-transport ([#7793](https://github.com/moq-dev/moq/pull/7793))

`Track.Consumer.fetchGroup()` and subscriptions to past groups now use standalone FETCH on drafts 18, 20, and 22. No API migration is needed. First-party publishers serve one group per FETCH; multi-group ranges require a publisher that serves them.

### IETF FETCH serves on-demand history ([#7794](https://github.com/moq-dev/moq/pull/7794))

A single-group IETF FETCH asks `track.requests()` for groups the publisher's cache no longer holds, or never held, through the same `Track.FillGroups` responder (`await requests.requestedFill()`) as moq-lite. Multi-group IETF FETCH remains unsupported.

### Retired packages

#### `@moq/pattern` is retired; use `@moq/net/prefix` ([#9800](https://github.com/moq-dev/moq/pull/9800), [#9251](https://github.com/moq-dev/moq/pull/9251))

`@moq/pattern` 0.2 is the last release. Grants and announcement scopes are path prefixes: a prefix covers its path and every path below it, segment by segment, and never holds a wildcard. Import `Prefix`, `Prefixes`, `InvalidPrefix`, `escape`, `unescape`, and `parts` from `@moq/net/prefix` (also `Path.Prefix`, `Path.Prefixes`, `Path.InvalidPrefix` from `@moq/net`).

| `@moq/pattern` 0.2 | `@moq/net/prefix` |
| --- | --- |
| `Pattern.subtree(p)` | `Prefix.parse(p)` |
| `Pattern.all()` | `Prefix.all()` |
| `new Patterns([...])` | `new Prefixes([...])`, or `Prefixes.parse(texts)` |
| `new Patterns([Pattern.all()])` | `Prefixes.all()` |
| `InvalidPattern` | `InvalidPrefix`, code `"wildcard"` or `"path"` |
| `Pattern.rebase(root)` returning `Patterns` | `Prefix.rebase(root)` returning `Prefix \| undefined` |
| `Patterns.overlaps(pattern)` | `Prefixes.overlaps(path)` |

`Pattern.parse` of a `*`, `**`, or partial segment has no replacement: `Prefix.parse` throws `InvalidPrefix` with code `"wildcard"`. To list, use the enclosing prefix and filter paths yourself; to grant, list each authorized prefix, since an enclosing prefix grants its whole subtree. `Pattern.literal(path)` has none either, since a prefix covers its subtree: compare the path. `captures`, `specificity`, `contains`, `asPrefix`, `head`, `hasGlobstar`, `isLiteral`, `intersect` on a single pattern, `Pattern.from`, `Pattern.empty`, `MAX_SEGMENTS`, `MAX_INTERSECTIONS`, `Segment`, `Specificity`, `compareSpecificity`, and `IntersectionError` are gone.

#### `@moq/flate` is retired ([#7046](https://github.com/moq-dev/moq/pull/7046))

`@moq/flate` 0.1 is the last release: compression is a property of a `@moq/net` track.
Where you ran a track's frames through `Encoder` and `Decoder` yourself, create the track with `broadcast.createTrack(name, { compression: "deflate" })` and write and read plain payloads. `@moq/net` compresses each group on the wire and hands every reader inflated frames.
Readers no longer inflate, so frames a publisher compressed itself read as compressed bytes: move a track's publisher and readers together, or publish under a new track name.
`@moq/net` exposes no standalone codec; to compress outside a track, use a DEFLATE library.

#### `@moq/binary` is retired ([#7046](https://github.com/moq-dev/moq/pull/7046))

`@moq/binary` 0.2 is the last release: an opaque payload is an ordinary `@moq/net` track. Create it with `broadcast.createTrack(name, { timescale: Time.Timescale.MILLI, compression: "deflate" })`, dropping `compression` where you used `"none"`.

- `Snapshot.Producer.update(payload, at)`: `track.writeFrame({ payload, timestamp: at })`, one group per value.
- `Stream.Producer.append(payload, at)`: open the log's one group with `const group = track.appendGroup({ payload, timestamp: at })`, add later payloads with `group.writeFrame({ payload, timestamp: at })`, and end it with `group.finish()` and `track.finish()`.
- `at` is required where it defaulted to `Time.Timestamp.now()`, and each group must start past the one before it: `next(track, at)` from `@moq/json` moves a tying stamp one unit past. A scale-less track (no `timescale`) takes `Time.Timestamp.unscaled(key)`.
- The consumers: `track.subscribe().ordered()`, then `readFrame()`, which yields each frame with its `group`. A snapshot reader keeps the newest group's frame; a stream reader that sees a second group has lost records, which `Rolled` used to report.

Readers no longer inflate, so move a track's publisher and readers together.

#### MoQ Boy is a demo, no longer published ([#8446](https://github.com/moq-dev/moq/pull/8446))

The `@moq/boy` npm package (with its `@moq/boy/element` entrypoint) and the `moq-boy` crate are no longer published; 0.4.1 and 0.5.28 are their last releases. The code moved to the private `demo/boy` package (the `<moq-boy>` element and viewer UI) and the unpublished `rs/moq-boy` binary that the hosted demo runs. There is no migration path: copy what you need from https://github.com/moq-dev/moq/tree/main/demo/boy and `rs/moq-boy`, or pin the last release. The Nix flake still builds the `moq-boy` package.

## 0.3 -> 0.4

### One `Connection` (#3614, #3636)

`Connection.Reload` is `new Connection({ url })`, which pools one connection per relay.
`closed` settles only on `close()`; the error that stopped retrying is `error`.

### Origins hold broadcasts (#2705, #3225)

`connection.publish(path, broadcast)` is `origin.createBroadcast(path)` then `publication.announce()` on the returned handle.
`connection.announced(prefix)` is `origin.announced(scope)`, yielding `{ prefix, kind, route }`.
`ignoreSelf` is gone: reflected announces are always dropped.

### Names mirror Rust (#3710)

| Before | After |
| --- | --- |
| `latencyMax` | `maxAge` (a `Time.Milli`) |
| `writeDatagram` | `insertDatagram` |
| `RemoteError` | `Error.Stream` / `Error.Session` |
