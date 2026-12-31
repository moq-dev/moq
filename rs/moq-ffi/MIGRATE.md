# Migrating moq-ffi

How to update your code for each breaking change, newest first.
These are the UniFFI names; each language wrapper has its own `MIGRATE.md` in its own casing.

## 0.22 -> 0.23

### Finished media follows catalog history

A finished media track with a known end now stays available to late subscribers only while the catalog retains it.
The catalog keeps at most 64 finished tracks and checks their max age as media advances or tracks change.
Eviction ends demand, removes the catalog entry and frees the name. Existing readers can drain their data.
A lookup by name can still read cached groups or reach a live track request handler.
Use a new name for new content even after eviction.

Finished raw tracks, JSON windows and media without a known end still stay until broadcast close.
JSON snapshots and streams finished without an end still leave at finish.
This supersedes the [earlier lifetime guarantee for finished media](#finished-tracks-stay-until-the-broadcast-ends-6157).

### Finishing and cutting media takes an end ([#15079](https://github.com/moq-dev/moq/pull/15079))

`MoqMediaTrackProducer::{cut, finish}` and `MoqVideoProducer::finish` take an `Option<MoqTimestamp>`, defaulting to `None` where the language has defaults: the exclusive end of the media. A finish's end has to be later than every frame's timestamp, or at least that frame's end when it has a duration, as Opus does. A cut's end only has to reach every frame's timestamp in the group: one right at the greatest closes the group without saying where the track ends. When a finish omits it, the end is known only from the last frame's duration, as with Opus, or a last `MoqMediaTrackProducer::cut` with an end past that frame. Otherwise the track stays until broadcast close, as video does: no end is guessed from its framerate. Byte-stream producers take none, as their input carries no timestamps.

### Track consumers split by read order

`MoqTrackConsumer` now reads arrival-order groups with `recv_group` only. Start-order reads use the new `MoqOrderedTrackConsumer`, selected with `MoqBroadcastConsumer::subscribe_track_ordered` or `MoqTrackProducer::consume_ordered`; it provides `next_group` and `read_frame`. Regenerate bindings and update callers that used `next_group` or `read_frame` on `MoqTrackConsumer` to select the ordered method at subscription time. `MoqError::AlreadyCommitted` remains for `MoqGroupConsumer::take`.

TLS and WebSocket configuration now use typed UniFFI variants. Construct `MoqClientTrust::System`, `Roots { roots, system }`, `Fingerprints { hashes }`, or `Insecure`, pair client credentials in `MoqTlsKeyPair`, choose `MoqServerTls::Files { certs }` or `Generate { hostnames }`, and choose `MoqWebSocketConfig::Enabled { delay }` or `Disabled`. Empty selections fail during configuration.

### Servers bind in the async constructor

`MoqServer::new(config)` and `server.listen()` are replaced by
`let server = MoqServer::listen(config).await?`. The returned server is already bound,
so read `server.local_addr()` synchronously and call `server.cert_fingerprints()` without
handling an error. `accept()` can be called immediately. `cancel()` still releases the
socket synchronously and the address and certificate fingerprints remain available after it.

### `openh264` no longer decodes ([#14783](https://github.com/moq-dev/moq/pull/14783))

A `MoqVideoDecoderOutput` whose `backend` is `Named { name: "openh264" }` now fails with
a no-decoder error: use `Software`, or `Named { name: "kodecs-h264" }`. `Software` and
automatic selection need no code change, though [some streams decode
differently](../moq-video/MIGRATE.md#022---023). `"openh264"` still names the software encoder.

### Video encoder input and output records ([#14813](https://github.com/moq-dev/moq/pull/14813))

Regenerate the bindings and rebuild them with the matching native library. Both
UniFFI record layouts changed. In record literals add `color: None` to
`MoqVideoEncoderInput` and `preset: None` to `MoqVideoEncoderOutput` to keep
limited-range BT.601 through 576 lines, BT.709 above, and low-latency encoding.
Callers with default arguments can omit both fields.

Set `MoqVideoColor` to describe I420 samples or choose the matrix and range
for RGBA conversion. Use `name()` and `applied()` on `MoqVideoEncoder` or
`MoqVideoProducer` to inspect the backend and its effective settings.
For example, OpenH264 applies `Balanced` when asked for `Quality`. An absent
report means the producer has no encoder open. An absent preset in a report
means the backend could not confirm a preset.

### Local mistakes and refused dials have their own errors ([#14799](https://github.com/moq-dev/moq/pull/14799))

`MoqError` gains three cases, so add them to an exhaustive match. `MoqError::retry` answers `Never` for each.

- `Refused { reason }`: a connection failure every later dial repeats, such as a URL no transport dials, a refused GOAWAY redirect, or a settled HTTP status like 404. It was `Connect`, which now means dialing again may work.
- `Invalid { reason }`: a timestamp you passed that does not fit its track, with the fix in its reason. It was a `Protocol` of kind `TimestampMismatch`, which now only reports a peer's frame. A scaled `MoqRange` time and a `MoqJsonWindowProducer` over an untimed track report it too. So does a media write that goes back before the previous group, which was `Codec` for encoded frames and `Mux` for raw ones, and an unscaled encoded frame, which was `Codec`.
- `Duplicate`: a track name the broadcast already holds. It was `Internal` from raw, datagram, and video tracks, `Media` from audio tracks, and `Codec` from importers.

```rust
// Before
Err(MoqError::Protocol { details }) if details.kind == MoqProtocolKind::TimestampMismatch => restamp(),
// After
Err(MoqError::Invalid { .. }) => restamp(),
```

### Video consumers estimate playout delay by default

`MoqVideo` gains the breaking optional `jitter` record field so catalog metadata reaches the
decoder. `MoqVideoDecoderOutput` also gains the breaking `estimate: bool` record field, which
defaults to `true`, and `MoqVideoConsumer::delay()` reports the current playout delay after each
read. These fields change the generated UniFFI record layouts, so regenerate the bindings and
rebuild the native library together. Swift and Kotlin aliases inherit the new estimate default. To
preserve their previous fixed-delay behavior, pass `estimate: false` with the desired `delay.min`.

## 0.22.7 -> 0.22.8

### Default builds fall back to software H.264 decoding ([#12637](https://github.com/moq-dev/moq/pull/12637))

A source build (`cargo build -p moq-ffi`) now decodes H.264 through the pure-Rust `kodecs-h264` when no hardware decoder opens, instead of failing.
Software H.264 encoding remains opt-in (`--features openh264`).
The published libraries still carry OpenH264, so they need no change.

## 0.4 -> 0.22

Every change below also reaches the generated bindings: regenerate them and rebuild the matching native library together.

### Build features ([#4608](https://github.com/moq-dev/moq/pull/4608), [#5771](https://github.com/moq-dev/moq/pull/5771), [#8851](https://github.com/moq-dev/moq/pull/8851))

The `audio`, `video`, and `android-logcat` features are removed: every build carries both codecs, and Android builds always log to logcat. Delete them from `features = [...]`.
The published libraries still carry the software H.264 fallback, but a source build (`cargo build -p moq-ffi`) leaves it out: add `--features openh264` to keep it.

### Android requires API 26 ([#9908](https://github.com/moq-dev/moq/pull/9908))

The Android libraries require Android 8.0 (API 26): raise the app's `minSdk` to 26, or stay on 0.4. They no longer bundle `libc++_shared.so`; an app whose own native code links `c++_shared` packages it itself, as AGP does for an app with C++ sources.

### Clients and servers take a config record ([#4519](https://github.com/moq-dev/moq/pull/4519))

`MoqClient::new()` and `MoqServer::new()` plus their setters are `MoqClient::new(MoqClientConfig)` and `MoqServer::new(MoqServerConfig)`. A value the native side cannot use fails construction with `MoqError::Config`, including a bad bind address that used to fail later as `Bind`.

| 0.4 setter | Config field |
| --- | --- |
| `set_bind` | `bind` |
| `set_tls_verify(false)` | `tls.insecure: true` |
| `set_tls_roots`, `set_tls_system_roots`, `set_tls_fingerprints`, `set_tls_cert`, `set_tls_key` | `tls.roots`, `tls.system_roots`, `tls.fingerprints`, `tls.cert`, `tls.key` |
| `set_quic_max_streams` | `quic.max_streams` |
| `set_websocket_enabled`, `set_websocket_delay(us)` | `websocket.enabled`, `websocket.delay` |
| `set_reconnect(false)` | `once: true` |
| `set_backoff` | `backoff` |
| `set_publish`, `set_consume` | `publish`, `consume` |
| server `set_tls_cert`, `set_tls_key`, `set_tls_generate` | `tls.cert`, `tls.key`, `tls.generate` |

New fields: `versions`, `tokens`, `timeout` / `timeout_unlimited`, `race`, `resolution_delay`, `tls.host_name`, `implementation`, and `quic` (`MoqQuicConfig { max_streams, idle_timeout, idle_timeout_unlimited, ping_interval, gso, mtu_discovery, congestion_control, qlog, keylog }`). `congestion_control` takes `MoqCongestionControl::bbr()`, `cubic()`, or `unlimited()`. A zero `timeout`, `quic.idle_timeout`, `quic.ping_interval`, or `quic.max_streams` is refused; use `timeout_unlimited`, `idle_timeout_unlimited`, or null. TLS files are read once at construction rather than reloaded.

`MoqBackoff` fields are optional: null takes the default. `max: 0` retries at once and `max_unlimited: true` uncaps the delay. `timeout: 0` gives up at the first failure, and the default (null) now retries forever where 0.4 gave up after 10 s of failures: set `timeout: Some(Duration::from_secs(10))` to keep that.

A server request's `set_publish` / `set_consume` are arguments to `MoqRequest::accept(publish, consume)`, where null inherits the server's origin. A server whose config sets neither `publish` nor `consume` gives each session its own fresh origin instead of sharing one across sessions: pass one `MoqOriginProducer` as both to share it. `MoqRequest::reject(401)` and `reject(403)` no longer mean unauthorized: call `reject_unauthorized()`. The `subscribe` origin is `consume`.

```rust
let client = MoqClient::new(MoqClientConfig {
	tls: MoqClientTls { insecure: true, ..Default::default() },
	consume: Some(origin),
	..Default::default()
})?;
```

### Client defaults leave the idle timeout unset ([#10367](https://github.com/moq-dev/moq/pull/10367))

`moq_client_defaults()` leaves `quic.idle_timeout` unset so each transport uses its own idle timeout. Display the `quic` and `qmux` fields from `moq_idle_timeout_defaults()` instead. QMux covers WebSocket, TCP, TLS, and Unix sockets. Set the config field only for a user override, which applies to both transports.

### Key logging is opt-in ([#5907](https://github.com/moq-dev/moq/pull/5907))

`SSLKEYLOGFILE` alone no longer writes TLS session secrets.
Set `MoqQuicConfig.keylog` to `Some(true)` as well to capture them; without `SSLKEYLOGFILE`, `MoqClient::new` and `MoqServer::new` fail.

### Connection state ([#9979](https://github.com/moq-dev/moq/pull/9979), [#8478](https://github.com/moq-dev/moq/pull/8478))

`MoqSession::status()` (`MoqConnectionStatus`) and `epoch()` are replaced by `state()`, a `MoqConnectionState { revision, connects, phase }`, and `state_changed(after)`, which waits for a revision past `after`. `MoqConnectionPhase` is `Connecting`, `Connected { version }`, `Disconnected`, `Migrating { version }`, `Closed`, or `Unknown` for a phase this version cannot name; each named phase carries the last `failure`. `connects` is the old `epoch()`.
`MoqClient::connect` still resolves once the first session is established, but the first dial is no longer retried: it returns the dial's error, or a relay's refusal of the credential, so an app started before its relay is reachable calls `connect` again. Once established, the session reconnects with `MoqBackoff` as before.

### Session shutdown drains

`MoqSession::shutdown()` still returns `()` at once, but it now requests a draining close instead of cancelling with code 0.
Await `closed()` to wait for the drain and receive delivery failures, or call `cancel(0)` to close at once, as `shutdown()` did.
`drain()` is removed: call `shutdown()` and then await `closed()` instead.

### `MoqTransport` variants ([#7345](https://github.com/moq-dev/moq/pull/7345))

`MoqTransport` loses `Iroh` and gains `WebTransport`, `Unknown`, and `Tls`, and its variants renumber. Drop the `Iroh` arm and add the new ones to an exhaustive match. A WebTransport session reports `WebTransport`, so `Quic` now means raw QUIC only, and a `tls://` stream session reports `Tls`, not `Tcp`.

### Durations are typed

Every duration is a UniFFI `Duration` instead of an integer microsecond field, and drops its `_us` suffix: each language receives its own duration type (`timedelta`, `TimeInterval`, `java.time.Duration`, `time.Duration`, Dart `Duration`, C++ `std::chrono` nanoseconds). `MoqBackoff.{initial_us, max_us, timeout_us}`, `MoqConnectionStats.rtt_us`, and `MoqTrackInfo.max_age_us` are `initial`, `max`, `timeout`, `rtt`, and `max_age`; `MoqAudioEncoderOutput.frame_duration_us: u32` is `frame_duration: Option<Duration>` (pass null where you passed 0 for the codec's own frame). The subscription and decoder `max_age_us` fields became `MoqDelay` (see those entries).
`MoqTrackConsumer::info()` no longer fails.
A duration handed out saturates at `i64::MAX` nanoseconds (about 292 years), so C, C++, and Go hold every value.

### "Epoch" means only the publisher epoch ([#5146](https://github.com/moq-dev/moq/pull/5146))

`MoqSession::epoch()` is `state().connects`, and `MoqAudioProducer::reset_epoch()` is `reanchor()`.

### Publishing goes through one `MoqRoute` handle

- `MoqOriginProducer::create_broadcast(path)` is `route(path, MoqRouteOptions)`, returning a `MoqRoute`. `MoqRoute::broadcast()` is the `MoqBroadcastProducer` to fill.
- `MoqBroadcastProducer::announce(MoqRoute)` and `unannounce()` are `MoqRoute::announce()` and `withdraw()`; re-pricing is `set_cost(cost)`. A route is visible at once unless `MoqRouteOptions.hidden`: pass `hidden: true` and call `announce()` after filling the catalog to keep the old create-then-announce order.
- `MoqRouteOptions { hidden, cost, identity }` replaces the `MoqRoute` record you announced with: the origin builds the hop chain, so `hops` and `anonymous` are gone, and `cold` is gone with no replacement.
- `MoqOriginProducer::dynamic(prefix, route)` and `MoqOriginDynamic` are `claim(prefix, MoqRouteOptions)` and `MoqClaim`. `requested_broadcast()` is `requested()`, which returns `None` once the claim is retracted or the origin closes instead of `Closed`. `update(route)` is gone; use `set_cost`, `announce`, and `withdraw`.
- `MoqBroadcastRequest::accept(broadcast)` is `route(options)`, which returns a `MoqRoute` for the requested path (create it hidden to fill it first, then `announce()`), or `serve(broadcast)` to answer with a broadcast you already hold under the claim's identity. A routed job mints its own identity unless its options name one, so a remote reader that resolved the path through the claim is reset onto the job once it announces: read such a path with `follow`.
- `MoqRoute::identity()` and `MoqClaim::identity()` report the stream's `MoqIdentity`, minted at creation and kept across `withdraw` and `announce`. Pass `MoqStableIdentity { id, epoch }` in `MoqRouteOptions.identity` only for a publisher that continues its group starts across restarts, raising `epoch` on each.

Hold the `MoqRoute` (or `MoqClaim`) for as long as the broadcast should stay announced. Dropping or cancelling it retracts the route, while `MoqBroadcastProducer::close()` still ends both; a broadcast handle alone no longer keeps it announced.

The `MoqRoute` record that `MoqAnnounce` reports is `MoqRouteInfo { cost, identity, available }`.

### A relaying origin sets `proxy` ([#10595](https://github.com/moq-dev/moq/pull/10595))

Sessions negotiate moq-lite-07 by default, which forwards only an origin's own claims. An application that relays between sessions through one origin sets `MoqOriginConfig.proxy: true`.

### `request` and `follow` name the two resolutions ([#7193](https://github.com/moq-dev/moq/pull/7193), [#7489](https://github.com/moq-dev/moq/pull/7489))

Rename `MoqOriginConsumer::request_broadcast(path)` to `request(path, identity)`, `announced_broadcast(path)` to `follow(path, identity)`, and `MoqAnnouncedBroadcast` to `MoqFollowing`.
`identity` is an `Option<Arc<MoqIdentity>>` (parse one with `MoqIdentity::parse(text)`), defaulting to null in every generated binding, which accepts whichever stream serves the path; pass one to refuse every other.
`request` resolves one stream: it retries as the routes covering the path change, and fails with a `MoqError::Protocol` of kind `Unroutable` only once discovery has synced with no covering route. `follow` hands out each stream that serves the path in turn.

### Announcements are a listing ([#7678](https://github.com/moq-dev/moq/pull/7678))

`MoqAnnounceConsumer::next` returns `Option<MoqAnnounceEvent>` instead of a `MoqAnnounceUpdate` object: `Present { announce }` where `active()` was true and `Absent { announce }` where it was false, plus `Unknown` for an event this version cannot name, which you read past. `MoqAnnounce` is a record with `prefix` and `route` (a `MoqRouteInfo`); `captures()` is gone, so derive what it held from `prefix`.

`MoqAnnounceConfig.filter` is removed: `prefix` scopes the listing (empty lists everything). A prefix with a leading, trailing, or doubled `/`, or any `*`, fails with `MoqError::InvalidPrefix` (was `InvalidPattern`), so `"live/"` becomes `"live"`, and a prefix outside the consumer's scope fails with `Unauthorized` instead of listing nothing. Another stream taking a path over keeps it `Present`, and a route's cost changing is not reported.

`MoqFollowing::available()` returns `Option<Arc<MoqBroadcastConsumer>>`: the broadcast serving the path on the first call, then on each later call the next stream to take the path over, or `None` once the path goes offline (or, for a follow pinned to an `identity`, once another stream takes it over). Handle `None` as offline: drop what you read and call `available()` again.

### A client asks only about what it watches ([#6165](https://github.com/moq-dev/moq/pull/6165))

On moq-lite, a client session asks its relay for announcements only under paths something watches, through `announced`, `request`, or `follow`, instead of under its whole scope at connect.
`MoqOriginConsumer::request` owns the discovery of its path, so it finds a broadcast the relay serves with nothing else watching first; no announcement stream is needed beside it.
moq-transport and moq-lite-03/04 sessions are unchanged.

### Paths with an empty segment are refused ([#6648](https://github.com/moq-dev/moq/pull/6648))

Every method taking a path, such as `MoqOriginProducer::route` and `MoqOriginConsumer::request`, returns an error for a path with a leading, trailing, or doubled `/` instead of collapsing it. Pass the canonical path, such as `room/cam`.

### Broadcast `finish` is removed

`MoqBroadcastProducer::finish()`, a deprecated alias for `close()`, is removed.
Call `MoqBroadcastProducer::close()` where you called `finish()`.
To end the content first, call `MoqMediaCatalogProducer::finish()`; the broadcast stays up until `close()`.

### Timestamps are exact

Every `timestamp_us: u64` is a `MoqTimestamp { value, scale }`: `MoqFrame`, `MoqMediaFrame`, `MoqDatagram`, `MoqAudioFrame`, `MoqVideoFrame`, and the decoded video frame's `timestamp()`. `timestamp_us: t` is `MoqTimestamp { value: t, scale: Some(1_000_000) }`. `scale` is null on a scale-less (untimed) track, where `value` is the group key: write `MoqTimestamp::unscaled(key)` there.
A raw track you publish is untimed by default: a null `MoqTrackInfo.timescale`, or a null `MoqTrackInfo`, no longer selects microseconds. Set `timescale: Some(1_000_000)` to keep 0.4's default. `MoqTrackInfo.timescale` is null on a received untimed track.
`MoqMediaCatalogProducer::now()` samples the broadcast clock for local-event stamps.

### Timestamps stop at 2^61 - 1 ([#6168](https://github.com/moq-dev/moq/pull/6168))

A `MoqTimestamp` input fails with `MoqError::TimeOverflow` past a `value` of `2^61 - 1`, the most moq-lite-05/06 can carry. A received timestamp past it fails the group as a malformed track. Clamp timestamps you build from unbounded input.

### Groups are created from their first frame ([#9848](https://github.com/moq-dev/moq/pull/9848), [#9961](https://github.com/moq-dev/moq/pull/9961))

`MoqTrackProducer::append_group()` is `append_group(frame)`, taking the group's first `MoqFrame`: no group exists without one. `MoqTrackProducer::create_group(sequence)`, for a group below the newest, moved to the track's requests handle as `MoqTrackRequests::create_group(frame)` (from `MoqTrackProducer::requests()`), beside `skip_groups(start, end)` and `drop_groups(start, end)`. A group is keyed by its first frame's timestamp, which `MoqGroupProducer::start()` and `MoqGroupConsumer::start()` return (was `sequence()`); on an untimed track write `MoqTimestamp::unscaled(key)`, choosing a key past the newest group. The same rename applies to `MoqMediaGroupConsumer::start()`, `MoqMediaGroupConfig.start`, `fetch_group(name, start)`, and `MoqTrackProducer::finish_at(final_start)`. A start at or before a group the track holds fails with `TimestampMismatch`.
A group skipped in a track you write out of order is no longer given up after a second: declare it with `skip_groups` or `finish_at`, or serve it from a fill.

```rust
let group = track.append_group(MoqFrame { payload, timestamp })?;
group.write_frame(next)?;
group.finish()?;
```

### A timed track refuses a group that rewinds ([#5803](https://github.com/moq-dev/moq/pull/5803))

On a timed track, `write_frame` on a `MoqTrackProducer` or `MoqGroupProducer`, and `append_group` / `create_group`, fail with a `MoqError::Protocol` of kind `TimestampMismatch` when a group's first frame starts before a lower group's or after a higher one's, or when a frame is stamped below the frame before it in its group ([#9794](https://github.com/moq-dev/moq/pull/9794)). A publisher whose timeline restarts publishes a new broadcast instead.

### Group `abort` takes no code ([#10112](https://github.com/moq-dev/moq/pull/10112))

`MoqGroupProducer::abort(error_code)` is `abort()`: its readers end with a `Protocol` error of kind `Cancel`, and a reader still owed the group asks the track's requests for it again. Call the new `skip()` instead for a group that will never exist.

### Track `abort` is `close` ([#10616](https://github.com/moq-dev/moq/pull/10616))

`MoqTrackProducer::abort(error_code)` is removed. Call `close()` to release the track without finishing it: a track nobody wants ends cleanly, and a reader that still wants it reads `Dropped`. Nothing carries an error code to a track's readers any more; to refuse a track with a code, call `MoqTrackRequest::reject(code)` before accepting it.

### Releasing a track producer ends it cleanly ([#9550](https://github.com/moq-dev/moq/pull/9550))

Releasing the last handle to a `MoqTrackProducer` while nobody wants the track ends it cleanly at its live edge instead of aborting it with `Dropped`. While a reader still wants it, the broadcast's request handler is asked for the track again when one is live; otherwise the reader reads `Dropped`. Release an unwatched producer where you waited to abort it.

### Readers read past a failed group ([#9847](https://github.com/moq-dev/moq/pull/9847), [#9529](https://github.com/moq-dev/moq/pull/9529))

`MoqTrackConsumer::read_frame` and the JSON snapshot and window consumers read past a group that failed for any reason, a publisher's group abort included, where they used to end the track with that error.
A reader holding several groups, such as a backlog or a replayed cache, now gets them in the subscription's group order, newest first by default: set `order: Some(MoqOrder::Ascending)` on the `MoqRange` to keep oldest first.

### Finished tracks stay until the broadcast ends ([#6157](https://github.com/moq-dev/moq/pull/6157))

A finished track, raw or media, now stays listed, with its catalog rendition and demand, until its broadcast closes, instead of unlisting when its producer finishes or is released.
Publish a replacement under a new name, and expect a finished track's demand watch to end with the broadcast.

### `MoqTrackInfo.max_age` is required ([#7729](https://github.com/moq-dev/moq/pull/7729))

`MoqTrackInfo.max_age_us: Option<u64>` is `max_age: Option<Duration>` with no default: null means no publisher limit (0.4 read null as 5 s), and zero serves only the live edge. Pass `Some(Duration::from_secs(5))` to keep 0.4's default. A null `MoqTrackInfo` advertises a zero max age. A received track's `info()` reports null when its publisher advertised no limit, so the record republishes unchanged.

### Priorities are signed ([#6142](https://github.com/moq-dev/moq/pull/6142))

`MoqTrackInfo.priority`, `MoqFetchGroupOptions.priority`, and the subscription priority (now `MoqRange.priority`) are `i8`, higher first, and 0 is the unset midpoint; `MoqGroupRequest::priority()` is `MoqFill::priority()`.
`MoqTrackInfo.priority` defaulted to 127 and now defaults to 0.
To keep a value's moq-lite byte, subtract 128 from it: 255 becomes 127, 128 becomes 0, and 0 becomes -128.

### Subscriptions take a delay and ranges ([#5732](https://github.com/moq-dev/moq/pull/5732), [#7697](https://github.com/moq-dev/moq/pull/7697), [#9265](https://github.com/moq-dev/moq/pull/9265), [#9719](https://github.com/moq-dev/moq/pull/9719))

`MoqSubscription { priority, max_age_us, group_start, group_end }` is `MoqSubscription { delay, ranges }`:

- `delay: MoqDelay { min, max }`, both `Option<Duration>`. `max` replaces `max_age_us`: how late a non-latest group may fall before it is skipped, null for no subscriber limit. 0.4's default `max_age_us: 0` is `max: Some(Duration::ZERO)`. `min` is the target latency: a range with no start joins live that far behind the edge (zero is the latest group), and null reaches back as far as `max` allows. A missing group is waited for up to `max`. Start from `moq_subscription_defaults()`.
- `ranges: Option<Vec<MoqRange>>`, null for one range with no start, which `delay` places, and an empty list for nothing. `MoqRange { start, end, priority, order }` takes `Option<MoqTimestamp>` times, unscaled keys in the track's timescale (`MoqTimestamp::unscaled(key)`): `group_start` and `group_end` named sequence numbers, and a range names each group by its start instead: `group_start: Some(g)` is `start: Some(MoqTimestamp::unscaled(first))`, `first` the first wanted group's start, and the exclusive `group_end: Some(e)` is the inclusive `end: Some(MoqTimestamp::unscaled(last))`, `last` the last wanted group's start, or an empty `ranges` when `e` is 0. A range with a start is a history floor whose groups never go stale, unlike a live join's `max`: to keep a live subscription's age budget above a floor, leave the range's start unset, so `delay` places it, keep any `end`, and skip groups below the floor in your read loop. A scaled timestamp fails with `TimestampMismatch`. A count of groups back has no replacement: name the group by its start.
- `priority` moves onto each `MoqRange`, as an `i8` (see "Priorities are signed"), next to the new `order`. Before moq-lite-07 the publisher sends every range at the highest priority any range asks.

A subscription now reads only the groups its own ranges cover. `MoqTrackConsumer::update(subscription)` returns `Result<(), MoqError>`, failing with `TimestampMismatch` on a time an untimed track can't serve.

### Track demand reports whether it is wanted ([#5930](https://github.com/moq-dev/moq/pull/5930), [#9054](https://github.com/moq-dev/moq/pull/9054))

`MoqTrackDemand::is_used`, `used`, and `unused` are gone, as are `name()`, `used()`, and `unused()` on `MoqTrackProducer`. `wanted()` returns whether anyone subscribes, and `wanted_changed()` waits for it to change (the first call returns at once). Loop on `wanted_changed()` until it returns true where you awaited `used()`, and false where you awaited `unused()`. A subscriber asking for a new group is `refresh()`, which `MoqTrackInfo.refresh` (`MoqTrackRefresh { ratio, interval }`) configures; read it as a consumer with `MoqTrackConsumer::refresh()`.

### Request handlers are `requests()` ([#6752](https://github.com/moq-dev/moq/pull/6752))

`MoqBroadcastProducer::dynamic()`, `MoqTrackProducer::dynamic()`, and `MoqTrackRequest::dynamic()` are `requests()`, returning `MoqBroadcastRequests` and `MoqTrackRequests`. `MoqBroadcastRequests::requested_track()` returns `Option<Arc<MoqTrackRequest>>`, null at the end instead of `Closed`. `MoqTrackRequest::abort(code)` is `reject(code)`. The origin's handler is `MoqOriginProducer::claim` (see "Publishing goes through one `MoqRoute` handle"), and the track's is a fill (see "Track requests hand out fills").

### Track requests hand out fills ([#6171](https://github.com/moq-dev/moq/pull/6171), [#8915](https://github.com/moq-dev/moq/pull/8915), [#9228](https://github.com/moq-dev/moq/pull/9228))

`MoqTrackDynamic` is `MoqTrackRequests` (from `MoqTrackProducer::requests()` or `MoqTrackRequest::requests()`), and `requested_group()` returning a `MoqGroupRequest` is `requested_fill()` returning `Option<Arc<MoqFill>>`, null once the track ends. A fill names a run of groups readers miss: `start()` (a `MoqPosition { group, frame }`), the exclusive `end()`, `priority()` (`i8`), and `order()`; `priority()` and `order()` fail with `Cancelled` once you `cancel()` the fill.

- `MoqGroupRequest::sequence()` is the key you pass to `MoqFill::accept(start)`, which returns the `MoqGroupProducer`. On a timed track, frame 0 must be stamped at `start`.
- `MoqGroupRequest::abort(code)` for a missing group is `MoqFill::drop_groups(start, end)`.
- Serve a fill by looping on `wanted_changed()` until it returns null, accepting one group per call: it returns the next group only once every group the fill accepted reached a reader, so the handler writes at its fastest reader's pace. `wanted()` returns at once. Serve the fills you take concurrently, since each waits on its own readers. `is_wanted(start)` and `unwanted(start)` tell when no reader waits for a group any more.

### `MoqGroupProducer::ready` paces a writer

`MoqGroupProducer::ready(size)` is a new async call that waits until a frame of `size` bytes fits a window ahead of the group's fastest reader. Await it before each `write_frame` so the writer waits for its fastest reader instead of evicting it, though not for slower readers. Existing writers are unchanged and still shed the group's front when they outpace their readers.

### Separate datagram tracks ([#9965](https://github.com/moq-dev/moq/pull/9965))

`MoqTrackProducer::append_datagram` and `MoqTrackConsumer::recv_datagram` are removed. Create a datagram track with `MoqBroadcastProducer::create_datagrams(name, info)` and read one with `MoqBroadcastConsumer::datagrams(name)`. Write with `MoqDatagramProducer::write(MoqDatagram { timestamp, payload })` and read with `MoqDatagramConsumer::recv()`. `MoqDatagram` loses `sequence`: a datagram is keyed by its timestamp, so make each one unique per track (the same timestamp always carries the same payload). `MoqDatagramInfo` has only `priority` and an optional `timescale`. Watch aggregate subscriber priority with `priority()` / `priority_changed(last)`, and handle on-demand datagram tracks with `MoqBroadcastRequests::datagrams()` / `MoqDatagramRequests::requested()`. Stream and datagram tracks of the same name have independent demand and lifetimes.

### Tracks received over moq-lite-05/06 are untimed ([#9954](https://github.com/moq-dev/moq/pull/9954))

A raw or datagram track received over moq-lite-05/06 arrives untimed: `MoqTrackConsumer::info()` reports a null `timescale`, and each frame and datagram carries `MoqTimestamp::unscaled(key)` (its group key, or a datagram's sequence) instead of the publisher's timestamp. Default sessions negotiate moq-lite-07, so this covers only a hop pinned to or falling back to moq-lite-05/06. Media in the Legacy, LOC, or CMAF containers carries its own time and is unaffected; `Raw` and `Cts` renditions read the transport timestamp and need every hop on moq-lite-07, or on moq-transport between 0.22 endpoints. A scale-less track you publish writes timestamp 0 on moq-lite-05/06.

### Compression moves to the track

`MoqBroadcastProducer::publish_binary_snapshot` / `publish_binary_stream`, `MoqBinarySnapshotProducer`, `MoqBinaryStreamProducer`, and `MoqBinaryConfig` are removed: publish opaque bytes on a `MoqTrackProducer` from `publish_track`, one group per value or per stream.
`MoqJsonSnapshotConfig.compression` and `MoqJsonStreamConfig` are removed: set `compression: Some(MoqCompression::deflate())` on the `MoqTrackInfo` you publish the track with. Consumers read a compressed track like a plain one.

### Data tracks wrap a track ([#4519](https://github.com/moq-dev/moq/pull/4519))

The broadcast's `publish_binary_*`, `publish_json_*`, and `subscribe_json_*` are gone.
Create the track with `publish_track` or `subscribe_track`, then wrap it.

```rust
let track = broadcast.publish_track("state".into(), Some(info))?;
let producer = MoqJsonSnapshotProducer::new(&broadcast, &track, config)?;
```

Likewise `MoqJsonStreamProducer::new(broadcast, track)` and `MoqJsonStreamConsumer::new(track)`; `MoqJsonSnapshotConsumer::new(broadcast, name, config)` subscribes itself. The binary producers have no wrapper: write a `MoqTrackProducer` directly. The JSON producers fail with `Codec` for a track from another broadcast or one already finished ([#10689](https://github.com/moq-dev/moq/pull/10689)).

### JSON consumers return `MoqJsonValue` ([#5677](https://github.com/moq-dev/moq/pull/5677))

`MoqJsonSnapshotConsumer::next` and `MoqJsonStreamConsumer::next` return `MoqJsonValue { value, timestamp }` instead of a string, with a `MoqTimestamp`.
Snapshot `next` now yields every state in order; call the new `MoqJsonSnapshotConsumer::latest` for the old collapse-to-newest read.

### Snapshot consumers subscribe themselves at a zero delay ([#7736](https://github.com/moq-dev/moq/pull/7736), [#8907](https://github.com/moq-dev/moq/pull/8907))

`MoqBroadcastConsumer::subscribe_json_snapshot` is `MoqJsonSnapshotConsumer::new(broadcast, name, config)`, where `config` is an optional `MoqJsonSnapshotConsumerConfig { priority, delay }` (null for priority 0 and a zero delay). It subscribes to the track itself; a refused subscription fails the first read. `next()` skips every group a newer one supersedes, and `latest()` no longer waits for a lower group the track still owes.

### JSON writes take a broadcast-clock timestamp ([#7691](https://github.com/moq-dev/moq/pull/7691))

`MoqJsonSnapshotProducer::update(value)` and `MoqJsonStreamProducer::append(value)` take a required `MoqTimestamp`, as do the new `MoqJsonWindowProducer::push` and `pop`. Stamp it on the broadcast clock, read with `MoqMediaCatalogProducer::now`, so the data shares the media's epoch.
Their constructors refuse a track created without a `timescale`: set one in `MoqTrackInfo`.

### JSON snapshot `delta_ratio` is `deltas`

`MoqJsonSnapshotConfig::delta_ratio` is replaced by `deltas: bool` (default `true`).
Set `deltas: false` where you set `delta_ratio: 0`.
Snapshot groups roll on joiner demand, which the producer answers on its own: publish the track with `MoqTrackInfo.refresh` (`MoqTrackRefresh { ratio: Some(8), interval: None }` matches the old default), or its groups roll only at their caps.

### Media lives in a `media` namespace ([#4519](https://github.com/moq-dev/moq/pull/4519), [#8907](https://github.com/moq-dev/moq/pull/8907))

The broadcast's `publish_audio`, `publish_video`, `publish_container`, their `_on_track` and `_stream` variants, `set_video_properties`, `set_catalog_section`, `subscribe_catalog`, `subscribe_media`, and `fetch_media_group` are gone.
Construct `MoqMediaTrackProducer::audio` / `video` from the broadcast, a `MoqMediaTarget` (`Named` or `Requested`), and the init record; or `MoqMediaContainerProducer`, `MoqMediaCatalogProducer`, `MoqMediaCatalogConsumer::subscribe`, `MoqMediaTrackConsumer::subscribe`, or `MoqMediaGroupConsumer::fetch`.
Producers drop `name`, `used`, and `unused`; read them through `demand()`.

```rust
let audio = MoqMediaTrackProducer::audio(&broadcast, MoqMediaTarget::Named { name: None }, init)?;
```

The 0.4 objects are renamed: `MoqMediaProducer` is `MoqMediaTrackProducer` (`MoqMediaProducer` is now the `Track` / `Stream` enum `MoqVideoInit.lower` takes), `MoqMediaStreamProducer` is `MoqMediaTrackStreamProducer`, `MoqContainerProducer` is `MoqMediaContainerProducer`, `MoqCatalogConsumer` is `MoqMediaCatalogConsumer`, and `MoqMediaConsumer` is `MoqMediaTrackConsumer`. `MoqMediaCatalogConsumer::subscribe(broadcast, delay)` takes a delay: pass zero to read only the newest catalog. It resolves only once the catalog track is confirmed, so a missing catalog fails `subscribe` instead of the first `next()`. `MoqCatalog` gains `timestamp`. `flush(timestamp_us)` and `seek(sequence)` are gone from the media and container producers: write the next frame at its timestamp, and a group starts there. `set_catalog_section` / `remove_catalog_section` are `MoqMediaCatalogProducer::set_section` / `remove_section`.

### Media track naming moves out of init

`MoqAudioInit::track` and `MoqVideoInit::track` are removed.
Pass that name through `MoqMediaTarget::Named { name }` when constructing `MoqMediaTrackProducer::audio` or `video`; init records describe the codec and media only.

### Container byte streams use the container producer ([#5919](https://github.com/moq-dev/moq/pull/5919))

`MoqContainerStreamProducer` (from `publish_container_stream`) has no replacement type: a container recovers its own framing, so `MoqMediaContainerProducer` takes chunks split anywhere.
Construct it with empty `data` and write the stream through it.
`MoqContainerInit`'s optional `timebase` shares one source's offset across container imports; leave it unset for independent offsets.

```rust
let stream = MoqMediaContainerProducer::new(&broadcast, MoqContainerInit { format, data: Vec::new(), timebase: None })?;
```

### `MoqContainerFormat::fmp4()` unwraps to Legacy ([#6250](https://github.com/moq-dev/moq/pull/6250))

A container import with `MoqContainerFormat::fmp4()` now publishes one Legacy frame per sample instead of one CMAF frame per fragment. The bindings have no CMAF passthrough; republish CMAF through the Rust `moq_mux::container::fmp4::Import::with_cmaf(true)` or `moq import fmp4 --cmaf`.

### Format selectors are objects ([#9359](https://github.com/moq-dev/moq/pull/9359), [#9129](https://github.com/moq-dev/moq/pull/9129), [#10689](https://github.com/moq-dev/moq/pull/10689))

`MoqAudioFormat`, `MoqVideoFormat`, `MoqContainerFormat`, `MoqVideoPixelFormat`, `MoqVideoCodec`, `MoqAudioSampleFormat`, and `MoqCompression` are objects built from constructors, comparable with `==` or `name()`: `MoqAudioFormat::Opus` is `MoqAudioFormat::opus()`, `MoqContainerFormat::Fmp4` is `MoqContainerFormat::fmp4()`, `MoqAudioSampleFormat::F32` is `MoqAudioSampleFormat::f32()`. The Annex B video formats are `MoqVideoFormat::h264()` and `h265()` (were `Avc3` and `Hev1`). `MoqAudioInit.format`, `MoqVideoInit.format`, `MoqContainerInit.format`, `MoqAudioEncoderInput.format`, and `MoqAudioDecoderOutput.format` hold an `Arc`.

### Media subscribe and fetch take a catalog rendition ([#5834](https://github.com/moq-dev/moq/pull/5834))

`MoqBroadcastConsumer::subscribe_media(name, container, subscription)` is `MoqMediaTrackConsumer::subscribe(broadcast, MoqMediaTrackConfig { rendition, subscription })`, and `fetch_media_group(name, sequence, container, options)` is `MoqMediaGroupConsumer::fetch(broadcast, MoqMediaGroupConfig { rendition, start, options })`. A `rendition` (`MoqRendition::Video` or `Audio`: the catalog `id` and its config) replaces the track name and container, and the consumer follows its `broadcast` and `track` itself, so drop any `resolve` call and the `track`-or-ID fallback.

```rust
let config = MoqMediaTrackConfig { rendition: MoqRendition::Video { id, config: video }, subscription: None };
```

### `MoqMediaGroupConsumer::new` takes a rendition ([#9553](https://github.com/moq-dev/moq/pull/9553))

`MoqContainer` gains `Raw`, `Cts`, and `Unknown`: add arms to an exhaustive match, and skip an `Unknown` rendition (subscribing to it fails with `UnsupportedConfig`). Pass the catalog `MoqRendition`, not its container, to `MoqMediaGroupConsumer::new(group, rendition)`.

### `resolve` takes a catalog rendition ([#9807](https://github.com/moq-dev/moq/pull/9807))

`MoqBroadcastConsumer::resolve` takes the catalog `MoqRendition` instead of its `reference`, and reads the reference from it.

### A broadcast reference waits for its sibling's announcement ([#6254](https://github.com/moq-dev/moq/pull/6254))

Resolving a rendition's `broadcast` reference, through `MoqBroadcastConsumer::resolve` and the rendition-based subscribes and fetches, now waits for a sibling nothing announces yet instead of failing as unroutable, so a late sibling plays once it is announced.
Where you skipped such a rendition on that error, bound the call yourself: cancel it or race it against a timeout.

### `stalled` is `enabled` ([#4915](https://github.com/moq-dev/moq/pull/4915))

`MoqVideo.stalled` is `enabled`, defaulting to true with the meaning inverted, and `MoqAudio` gains `enabled`.

### Video rendition preference

`MoqVideo` gains `preference: i32`. Set it to `0` in record literals to keep the default ranking; higher values are preferred and compatibility transcodes use `-1`.

### Catalog renditions carry their warmup ([#7864](https://github.com/moq-dev/moq/pull/7864))

`MoqAudio` gains `warmup`, the catalog's decoder warmup, null when absent. `MoqMediaTrackConsumer::subscribe` reads it from the rendition: it starts that much further back than the subscription's min delay and asks the publisher for its max delay plus the warmup, while it still skips at the max delay alone. `MoqAudioConsumer::subscribe` now honors it too.
The field defaults to null, so only code that builds these records exhaustively, such as a Rust struct literal or an unkeyed Go literal, changes. Pass the rendition from the catalog unchanged to keep its warmup.

### Native codecs have audio and video namespaces ([#5694](https://github.com/moq-dev/moq/pull/5694), [#10689](https://github.com/moq-dev/moq/pull/10689))

`MoqBroadcastProducer::encode_audio` is `MoqAudioProducer::new(catalog, options)` and `encode_video` is the async `MoqVideoProducer::open(catalog, options)`, taking the broadcast's `MoqMediaCatalogProducer`. `MoqVideoProducer`'s `write`, `cut`, `set_bitrate`, and `finish` are async: await each before the next, and drop frames a capture callback produces while a call is in flight (`MoqError::Busy`).
`MoqBroadcastConsumer::decode_audio` / `decode_video` are `MoqAudioConsumer::subscribe(broadcast, MoqAudioTrackConfig { id, rendition, output })` / `MoqVideoConsumer::subscribe(broadcast, MoqVideoTrackConfig { id, rendition, output })`, taking the catalog ID and rendition in place of the track name.
The producers' `name()`, `used()`, and `unused()` are gone; read subscriber state through `demand()`. `reset_epoch()` is `reanchor()`.
`MoqVideoEncoderOutput.gop: Option<u32>` (frames) is `join: Option<Duration>`, the group duration: `gop: Some(60)` at 30 fps is `join: Some(Duration::from_secs(2))`; zero is refused. `kind: MoqVideoEncoderKind` is `backend: Option<MoqVideoBackend>`: `Auto` is gone, so pass `None` for it and wrap the others in `Some`. `MoqVideoDecoderOutput` gains the same optional `backend`.
`MoqAudioEncoderOutput.bitrate` is a `u64`.
`MoqVideoCodec` and `MoqVideoPixelFormat` are objects (`MoqAudioCodec` already was): `MoqVideoCodec::H264` is `MoqVideoCodec::h264()`, `MoqVideoPixelFormat::Rgba` is `MoqVideoPixelFormat::rgba()`.
Codec-only encoders, the async `MoqAudioEncoder::open(output)` and `MoqVideoEncoder::open(input, output)`, encode without publishing; their `encode`, `flush`, `set_bitrate`, and `finish` are async.

```rust
let catalog = MoqMediaCatalogProducer::new(broadcast)?;
let video = MoqVideoProducer::open(&catalog, MoqVideoProducerOptions { input, output, track: None, bandwidth: None, lower: None }).await?;
let frames = MoqVideoConsumer::subscribe(&consumer, MoqVideoTrackConfig { id, rendition, output: decoder }).await?;
```

### Exact encoder rates and publication options

Encoder configuration is breaking: `MoqVideoEncoderInput.framerate` is now a
`MoqVideoFrameRate { numerator, denominator }` (use `{30, 1}` for 30 fps or
`{30000, 1001}` for NTSC). Zero components and rates above 1,000,000 fps are
refused. `track` moves out of both encoder output records into
`MoqAudioProducerOptions` / `MoqVideoProducerOptions`, alongside `input`,
`output`, and optional `bandwidth`. `MoqAudioProducer::new` and the async
`MoqVideoProducer::open` take `(catalog, options)`; codec-only encoders keep
their input/output arguments and take no publication settings.

### Decoder outputs take a `MoqDelay` ([#7311](https://github.com/moq-dev/moq/pull/7311))

`MoqAudioDecoderOutput.max_age_us` is `delay: Option<MoqDelay>` plus `estimate: bool` (default `true`), and `MoqVideoDecoderOutput.max_age_us` is `delay: Option<MoqDelay>`. `max` (null for no limit) is the old `max_age_us`; `min` is the playout delay, where a cold join starts. A null `delay` is zero for both. A fixed audio playout delay `d` is `delay: MoqDelay { min: Some(d), max }` with `estimate: false`; with `estimate` it floors the estimate instead. Both records gain an optional `start: MoqDecodeStart` (`Oldest` by default, `Latest` to skip a backlog).

### Decoders read gaps and ends

`MoqAudioConsumer::next` returns `MoqAudioRead`, `MoqVideoConsumer::next` returns `MoqVideoRead`, and `MoqMediaTrackConsumer::next` returns `MoqMediaRead`, instead of a bare frame. Take the frame from the `Frame { frame }` variant where you used the return value before. `Gap { timestamp, duration }` marks lost media and `End { end }` where the publisher stopped its encoder; what follows either does not continue what came before, so restart playback there, or skip them to keep the old behavior. `Unknown` is a kind of read this version cannot name: read past it. `None` still means the track ended.

### Decoded video frames own their surface

`MoqVideoConsumer` frames are `Arc<MoqVideoDecodedFrame>` objects with `timestamp()` (a `MoqTimestamp`), `width()`, `height()`, `pixels(format)`, `surface()`, and `close()`, which releases the frame's pixels before the handle goes.
`MoqVideoDecoderOutput.format` is gone; set `surface: true` to keep the decoder's native surface, readable as an optional `MoqVideoSurface` (`PixelBuffer` or `Unknown`). `pixels` and `surface` fail with `Closed` after `close()`.
Read RGBA with `pixels(MoqVideoPixelFormat::rgba())` instead of `data`.

### Decoders refuse a disabled rendition ([#7942](https://github.com/moq-dev/moq/pull/7942))

`MoqAudioConsumer::subscribe` and `MoqVideoConsumer::subscribe` fail with `MoqError::NotFound` when the rendition's `enabled` is false, instead of subscribing and waiting for a re-enable. Pick an enabled rendition from the latest catalog, and close a decoder whose rendition a newer catalog disables.

### Media setup refusals are typed

Audio and video subscribe setup now reports `UnsupportedConfig` when the decoder refuses a codec, layout, or description, or when every video decoder for the codec reports that this device cannot decode the stream. Handle this variant to try another rendition instead of inspecting an audio/video error message or `Unsupported`. Decoder faults, such as a missing driver or no device, and later peer and decode failures keep their existing errors.

### `MoqAllocator` ([#6751](https://github.com/moq-dev/moq/pull/6751), [#5845](https://github.com/moq-dev/moq/pull/5845))

`MoqBandwidth` is `MoqAllocator`, and `MoqSession::bandwidth()` is `allocator()`, matching `moq_net::bandwidth::Allocator`. `MoqReservation::grant()` is `rate()`, matching `moq_net::bandwidth::Reservation::rate()`. The `bandwidth` option field on audio and video producers keeps its name.
`reserve` takes a `MoqTrackDemand` instead of a `MoqTrackProducer`, so raw, media, and JSON tracks reserve the same way, and it no longer fails: pass `track.demand()?`.

### An idle reservation reads the share it would get ([#6781](https://github.com/moq-dev/moq/pull/6781))

`MoqReservation::rate` reports the slice the track would get back while nothing subscribes to it, instead of `None`; it still claims nothing from the other tracks.
A sender that relied on `None` to hold its rate while unwatched should check the track's demand instead.

### Receive estimates come from `MoqSession::recv_bandwidth` ([#5777](https://github.com/moq-dev/moq/pull/5777))

The connection stats no longer carry a receive estimate.
Hold the consumer `MoqSession::recv_bandwidth` returns to request PROBE, read it with `rate()` or wait with `rate_changed()`, and drop it to stop. `MoqConnectionStats::estimated_recv_rate_bps` is gone.

```rust
let bandwidth = session.recv_bandwidth();
let rate = bandwidth.as_ref().and_then(|b| b.rate());
```

### Errors ([#8391](https://github.com/moq-dev/moq/pull/8391), [#8955](https://github.com/moq-dev/moq/pull/8955), [#9969](https://github.com/moq-dev/moq/pull/9969))

`MoqError`, `MoqProtocolKind`, and `MoqTransport` gained and lost variants, so an exhaustive match needs updating:

- `MoqError` loses `Reject` (nothing produced it), `InvalidRoute`, and `InvalidPattern`, and gains `Dropped`, `Expired`, `InvalidPrefix`, `InvalidIdentity`, `Config`, `UnsupportedCatalog`, `UnsupportedConfig`, and `OutOfRange`. A reader of a producer released unfinished gets `Dropped` where 0.4 gave `Internal`.
- `MoqProtocolKind` loses `KeyValueFormatting` and `SessionClosed`, and gains `TooManyRequests`, `Expired`, `MalformedAuthToken`, `Unsupported`, `ControlTimeout`, `GroupTooLarge`, and `Skip`. A track or group whose session closed raises `Closed` instead of `Protocol` with `SessionClosed`; `is_shutdown()` covers it. A code with no kind reports `Unknown` with `code` kept, and a session closed with NOT\_SUPPORTED reports code 0x30 instead of 0x1.
- A received NOT\_FOUND or UNAUTHORIZED stream code reads as `NotFound` or `Unauthorized` instead of `Protocol` with that kind. A cancelled stream reads as `Protocol` with kind `Cancel`, and `Cancelled` means only that you cancelled the handle yourself. A clean session close, such as `cancel(0)` then `closed()`, reports `Closed` instead of `Cancelled`. A stream a peer resets with NOT\_SUPPORTED reads as `Unsupported` instead of `Protocol`.
- Audio and video errors wrapping a transport, container, or timestamp failure arrive as `Protocol`, `NotFound`, `Closed`, `TimeOverflow`, and so on, instead of `Audio`/`Video`. A catalog whose reference escapes the root fails with `Media` instead of `Mux`, as does setting a reserved catalog section.
- New: `moq_error_retry(err)` returns a `MoqRetry` (`Same`, `Reroute`, `Never`) saying whether to retry a failed call, and `moq_error_is_auth(err)` / `moq_error_is_shutdown(err)` classify it; prefer them to matching kinds.

### Error payloads are named

`MoqError` cases that carried a positional string (`Transport`, `Internal`, `Connect`, ...) name it `reason`, so match `MoqError::Transport { reason }`.
The Display text is unchanged.

### Background panics are reported ([#5562](https://github.com/moq-dev/moq/pull/5562))

A panic in a binding-owned background task reports `MoqError::Task { reason }` with the panic message, and other objects keep running.

### Logging

`moq_log_level` fails on a `RUST_LOG` with span or field filters, and skips empty directives (a trailing comma) ([#9900](https://github.com/moq-dev/moq/pull/9900)).

## 0.3 -> 0.4

### Publish split by kind

`publish_media*` is `publish_audio`, `publish_video`, or `publish_container`, each taking its own init (`MoqAudioInit` with a `MoqAudioFormat` for audio).
The raw encoder paths that used to be `publish_audio` / `publish_video` are `encode_audio` / `encode_video`.

### Renames

| Before | After |
| --- | --- |
| durations in milliseconds | microseconds (`max_age_us`, `MoqBackoff.initial_us`) |
| `estimated_send_bitrate` / `estimated_recv_bitrate` | `estimated_send_rate` / `estimated_recv_rate` |
| `set_tls_disable_verify(bool)` | `set_tls_verify(bool)` |
| `MoqAnnounced` | `MoqAnnounceConsumer` |
| `MoqAnnouncement` | `MoqAnnounceUpdate` |
| `MoqBroadcastRequest::abort` | `reject` |
| `MoqOriginOptions` | `MoqOriginConfig` |
| `MoqAudioCodec` enum | an `opus()` object (#3671) |

### Setters are fallible (#3642)

Client and server setters return an error (`Busy` during connect or listen) instead of dropping the value, so handle it.

### Protocol errors are structured

`MoqError::Protocol` carries a `MoqProtocolError` (scope, wire code, kind) in its `details` field instead of a flattened message.

### Track and group `finish()` keep the handle

`finish()` keeps the handle open, so a later `abort()` can still run.
