# Migrating @moq/room

How to update your code for each breaking change, newest first.

## 0.2 -> 0.22

### `Room`, `Remote`, `Member`, and `Local` take an origin instead of a connection ([#10716](https://github.com/moq-dev/moq/pull/10716))

Pass the connection's origin, plus its `viewers` (for the members that download) or its `allocator` (for the broadcasts `Local` publishes), instead of the `Net.Connection`:

```ts
const room = new Room({ origin: connection.origin, viewers: connection.viewers, identity, prefix });
const local = new Local({ origin: connection.origin, bandwidth: connection.allocator, identity });
```

`new Remote({ connection, identity })` is `new Remote({ origin: connection.origin, viewers: connection.viewers, identity })`, and `Member` takes the same `origin` and `viewers`. `Room.connection` is gone.

### Inputs and outputs move under `in` and `out` ([#9365](https://github.com/moq-dev/moq/pull/9365), [#9921](https://github.com/moq-dev/moq/pull/9921), [#10716](https://github.com/moq-dev/moq/pull/10716))

| 0.2 | 0.22 |
| --- | --- |
| `room.identity`, `room.enabled`, `room.prefix` | `room.in.identity`, `room.in.enabled`, `room.in.prefix` |
| `room.remotes` | `room.out.remotes` |
| `remote.camera`, `remote.screen`, `remote.preview` | `remote.out.camera`, `remote.out.screen`, `remote.out.preview` |
| `member.preview` | `member.out.preview` |
| `local.identity` | `local.in.identity` |
| `local.preview` | `local.out.preview` |

`room.out.remotes` is a `Getter<ReadonlyMap<..>>`: copy it with `new Map(room.out.remotes.peek())` if you need to mutate it.

### `Local` groups each device's fields ([#8945](https://github.com/moq-dev/moq/pull/8945), [#9921](https://github.com/moq-dev/moq/pull/9921))

| 0.2 | 0.22 |
| --- | --- |
| `local.camera` (the broadcast) | `local.camera.broadcast` |
| `local.cameraEnabled` | `local.camera.enabled` |
| `local.webcam` | `local.camera.source` |
| `local.cameraCapture` | `local.camera.capture` |
| `local.microphone` (the source) | `local.microphone.source` |
| `local.microphoneEnabled` | `local.microphone.enabled` |
| `local.screen` (the broadcast) | `local.screen.broadcast` |
| `local.screenEnabled` | `local.screen.enabled` |
| `local.share` | `local.screen.source` |
| `local.screenCapture` | `local.screen.capture` |

`LocalProps.cameraEnabled`, `microphoneEnabled`, and `screenEnabled` are `camera: { enabled }`, `microphone: { enabled }`, and `screen: { enabled }`. These and `LocalProps.enabled` take `boolean | Signal<boolean>` instead of `GetterInit<boolean>`: pass a plain boolean, or a `Signal` you share with the app (a read-only `Getter` diverged once either side wrote).

### `Member` takes props and plays through its `player` ([#8296](https://github.com/moq-dev/moq/pull/8296), [#9921](https://github.com/moq-dev/moq/pull/9921), [#10716](https://github.com/moq-dev/moq/pull/10716))

`new Member(kind, path, connection)` is `new Member({ kind, path, origin: connection.origin, viewers: connection.viewers })` (`MemberProps`).
`member.broadcast`, `renderer`, `emitter`, `video`, and `audio` are gone: draw with `canvas`, `muted`, and `volume`, and read the rest through `member.player`, as in `member.player.broadcast`, `member.player.renderer.out.timestamp`, `member.player.video.out.stats`, `member.player.audio.out.stats`, and `member.player.audio.out.timestamp`.

### `Remote` follows its paths ([#9365](https://github.com/moq-dev/moq/pull/9365), [#9921](https://github.com/moq-dev/moq/pull/9921))

`Remote.attach`, `detach`, and `empty` are gone: `RemoteProps` takes optional `camera` and `screen` (`GetterInit<Path.Valid | undefined>`), which a standalone `Remote` watches while set; `Room` feeds them itself.

### Chat is `Chat.Producer` and `Chat.Consumer`, and reads carry their send time ([#6274](https://github.com/moq-dev/moq/pull/6274), [#9921](https://github.com/moq-dev/moq/pull/9921), [#10716](https://github.com/moq-dev/moq/pull/10716))

- `Chat.Publisher` and `Chat.Subscriber` are `Chat.Producer` and `Chat.Consumer`, with the same `create` and `subscribe` constructors. `Chat.Publisher.finish()` is `Chat.Producer.close()`.
- `Chat.Subscriber.recv()` is `Chat.Consumer.next()`, and it returns `{ value, at }` (`Timed<Chat.Event>` from `@moq/net`): `value` is the event `recv()` used to return, and `at` is its frame's timestamp. Read `(await consumer.next())?.value` where you used the event directly.

### `Chat.HISTORY` is a `Duration` ([#5706](https://github.com/moq-dev/moq/pull/5706), [#8295](https://github.com/moq-dev/moq/pull/8295))

`Chat.HISTORY` is a `Duration` from `@moq/clock` (re-exported as `Clock.Duration`) instead of milliseconds. Use `Chat.HISTORY.asMillis()` where you need milliseconds.

### Chat tracks are timed ([#4968](https://github.com/moq-dev/moq/pull/4968))

`Chat.info()` includes a `timescale`, so a chat track you create yourself must declare one before writing timestamps.
Create it with `broadcast.createTrack(Chat.TRACK, Chat.info())`.

### `Metadata.serve` returns a closable publication ([#10413](https://github.com/moq-dev/moq/pull/10413))

`serve(broadcast, user, preview, effect)` is `const metadata = Metadata.serve(broadcast, { user, preview })`, which returns a `Metadata.Served`. Call `metadata.close()` when done, or register `effect.cleanup(() => metadata.close())` for an effect-scoped lifetime.
A second `Metadata.serve` on the same `Publish.Broadcast` throws, even after `close()`: use a new broadcast to publish metadata again.

### Metadata and path helpers move under `Metadata` and `Paths` ([#9921](https://github.com/moq-dev/moq/pull/9921))

- `consume`, `serve`, `userFields`, `PRIORITY`, `TRACK`, and the `Consumed`, `ExtendedCatalog`, `HangCatalog`, `Preview`, `TrackRef`, `User`, `UserFields`, `UserInput`, and `UserProps` types are under `Metadata`: `import { consume, Preview } from "@moq/room"` is `import { Metadata } from "@moq/room"` with `Metadata.consume` and `Metadata.Preview`.
- `broadcastPath`, `isKind`, `KIND`, `Kind`, `kindFromSegment`, `Parsed`, and `parse` are under `Paths`.
- `TRACK.chat`, `TRACK.location`, and `HangCatalog.{chat, location}` are gone. Room chat is `Chat.TRACK`; an app keeping its own `hang` catalog entries still can, since `Metadata.serve` leaves unknown keys in place.

### Dependency re-exports are gone ([#6454](https://github.com/moq-dev/moq/pull/6454))

`@moq/room` no longer re-exports the `Hang`, `Net`, `Publish`, `Signals`, and `Watch` namespaces. Import from `@moq/hang`, `@moq/net`, `@moq/publish`, `@moq/signals`, and `@moq/watch` directly, and declare them in your app's dependencies. `Clock` (`@moq/clock`) is still re-exported.

### Members claim a viewer target from the catalog ([#8018](https://github.com/moq-dev/moq/pull/8018))

Each remote `Member`'s player now holds a viewer on its `viewers` while it downloads, so a relay that probes raises the receive estimate toward the member's best enabled rendition.
Override every member at once with `connection.viewers.peek()?.setTarget(target)`, or set it to `0` to send no PROBE target.

### Turning the microphone off mutes it ([#7942](https://github.com/moq-dev/moq/pull/7942))

`local.microphone.enabled.set(false)` still releases the microphone, but the camera broadcast's audio rendition now stays enabled in the catalog, sending nothing, so listeners stay subscribed and hear the next word at once.

### `claims` refuses an identity with an empty segment ([#6648](https://github.com/moq-dev/moq/pull/6648))

`claims(room, identity)` throws on an identity with a leading, trailing, or doubled `/` instead of collapsing it: pass `alice`, not `alice/`.
