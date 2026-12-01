# 0.22 migration ledger: moq-ffi, Python, and Kotlin

## rs/moq-ffi (moq-ffi 0.4.28 -> 0.22)

The `## Unreleased` section is a changelog of `main`, not a net migration from 0.4.28: most of the surface it names changed again before the cut. Every correction below states the net change from the 0.4.28 API (`git show origin/release:rs/moq-ffi/src/...`), so a later PR's Impact text that only describes a `main`-to-`main` step is folded in here and must not be copied separately (see Disposition).

### Corrections to `## Unreleased`

- "`MoqFill::wanted_changed` waits for a reader to pick up the group served before": `MoqFill` did not exist in 0.4.28, so this is the fill API itself ([#6171](https://github.com/moq-dev/moq/pull/6171), [#8915](https://github.com/moq-dev/moq/pull/8915), [#9228](https://github.com/moq-dev/moq/pull/9228), [#8017](https://github.com/moq-dev/moq/pull/8017)). Replace with:
  > ### Track requests hand out fills
  >
  > `MoqTrackDynamic` is `MoqTrackRequests` (from `MoqTrackProducer::requests()` or `MoqTrackRequest::requests()`), and `requested_group()` returning a `MoqGroupRequest` is `requested_fill()` returning `Option<Arc<MoqFill>>`, null once the track ends. A fill names a run of groups readers miss: `start()` (a `MoqPosition { group, frame }`), the exclusive `end()`, `priority()` (`i8`), and `order()`. It also carries time starts, as key `start().group`.
  >
  > - `MoqGroupRequest::sequence()` is the key you pass to `MoqFill::accept(start)`, which returns the `MoqGroupProducer`. On a timed track, frame 0 must be stamped at `start`.
  > - `MoqGroupRequest::abort(code)` for a missing group is `MoqFill::drop_groups(start, end)`.
  > - Serve a fill by looping on `wanted_changed()` until it returns null, accepting one group per call: it returns the next group only once every group the fill accepted reached a reader, so the handler writes at its fastest reader's pace. `wanted()` returns at once. Serve the fills you take concurrently, since each waits on its own readers. `is_wanted(start)` and `unwanted(start)` tell when no reader waits for a group any more.
- "Socket sessions": drop the first paragraph. Sockets never shipped and [#9029](https://github.com/moq-dev/moq/pull/9029) removed them; its claim that an unfinished group producer resets with `Unroutable` was overturned by [#8881](https://github.com/moq-dev/moq/pull/8881) (it ends with `Dropped`, as in 0.4.28). Replace the entry with:
  > ### `MoqGroupProducer::ready` paces a writer
  >
  > `MoqGroupProducer::ready(size)` is a new async call that waits until a frame of `size` bytes fits a window ahead of the group's fastest reader. Await it before each `write_frame` so the writer waits for its fastest reader instead of evicting it, though not for slower readers. Existing writers are unchanged and still shed the group's front when they outpace their readers.
- "Announcements are a listing ([#7678](https://github.com/moq-dev/moq/pull/7678))": it describes a `main`-only `Start`/`Update`/`End`/`Restart`/`Takeover` event and `instance`. Net from 0.4.28 ([#7678](https://github.com/moq-dev/moq/pull/7678), [#9151](https://github.com/moq-dev/moq/pull/9151), [#9800](https://github.com/moq-dev/moq/pull/9800), [#9720](https://github.com/moq-dev/moq/pull/9720), [#5700](https://github.com/moq-dev/moq/pull/5700)). Replace with:
  > ### Announcements are a listing
  >
  > `MoqAnnounceConsumer::next` returns `Option<MoqAnnounceEvent>` instead of a `MoqAnnounceUpdate` object: `Present { announce }` where `active()` was true and `Absent { announce }` where it was false. `MoqAnnounce` is a record with `prefix` and `route` (a `MoqRouteInfo`); `captures()` is gone, so derive what it held from `prefix`.
  >
  > `MoqAnnounceConfig.filter` is removed: `prefix` scopes the listing (empty lists everything). A prefix with a leading, trailing, or doubled `/`, or any `*`, fails with `MoqError::InvalidPrefix` (was `InvalidPattern`), so `"live/"` becomes `"live"`, and a prefix outside the consumer's scope fails with `Unauthorized` instead of listing nothing. Another stream taking a path over keeps it `Present`, and a route's cost changing is not reported.
  >
  > `MoqAnnouncedBroadcast` is `MoqFollowing` (see "`request` and `follow` name the two resolutions"). Its `available()` returns `Option<Arc<MoqBroadcastConsumer>>`: the broadcast serving the path on the first call, then on each later call the next stream to take the path over, or `None` once the path goes offline (or, for a follow pinned to an `identity`, once another stream takes it over). Handle `None` as offline: drop what you read and call `available()` again.
- "Publishing goes through one `MoqRoute` handle": names `route_prefix`, `MoqPublication`, `MoqOriginRequests`, `MoqBroadcastPrepared`, `instance_id()`, and `instance`, none of which 0.4.28 or HEAD has ([#8292](https://github.com/moq-dev/moq/pull/8292), [#9720](https://github.com/moq-dev/moq/pull/9720), [#8366](https://github.com/moq-dev/moq/pull/8366)). Replace with:
  > ### Publishing goes through one `MoqRoute` handle
  >
  > - `MoqOriginProducer::create_broadcast(path)` is `route(path, MoqRouteOptions)`, returning a `MoqRoute`. `MoqRoute::broadcast()` is the `MoqBroadcastProducer` to fill.
  > - `MoqBroadcastProducer::announce(MoqRoute)` and `unannounce()` are `MoqRoute::announce()` and `withdraw()`; re-pricing is `set_cost(cost)`. A route is visible at once unless `MoqRouteOptions.hidden`: pass `hidden: true` and call `announce()` after filling the catalog to keep the old create-then-announce order.
  > - `MoqRouteOptions { hidden, cost, identity, epoch }` replaces the `MoqRoute` record you announced with: the origin builds the hop chain, so `hops` and `anonymous` are gone, and `cold` is gone with no replacement.
  > - `MoqOriginProducer::dynamic(prefix, route)` and `MoqOriginDynamic` are `claim(prefix, MoqRouteOptions)` and `MoqClaim`. `requested_broadcast()` is `requested()`, which returns `None` once the claim is retracted or the origin closes instead of `Closed`. `update(route)` is gone; use `set_cost`, `announce`, and `withdraw`.
  > - `MoqBroadcastRequest::accept(broadcast)` is `route(options)`, which returns a `MoqRoute` for the requested path (create it hidden to fill it first, then `announce()`), or `serve(broadcast)` to answer with a broadcast you already hold under the claim's identity.
  > - `MoqRoute::identity()` and `MoqClaim::identity()` report the stream's `MoqIdentity`, minted at creation and kept across `withdraw` and `announce`. Name a stable one in `MoqRouteOptions.identity` only for a publisher that continues its group starts across restarts, raising `epoch` on each.
  >
  > Hold the `MoqRoute` (or `MoqClaim`) for as long as the broadcast should stay announced. Dropping or cancelling it retracts the route, while `MoqBroadcastProducer::close()` still ends both; a broadcast handle alone no longer keeps it announced.
  >
  > The `MoqRoute` record that `MoqAnnounce` reports is `MoqRouteInfo { cost, identity, available }`.
- "Catalog renditions carry their warmup ([#7864](https://github.com/moq-dev/moq/pull/7864))": [#8960](https://github.com/moq-dev/moq/pull/8960) removed the video warmup. Replace "`MoqVideo` and `MoqAudio` gain `warmup`" with "`MoqAudio` gains `warmup`", and "`MoqAudioConsumer::subscribe` and `MoqVideoConsumer::subscribe` now honor it too" with "`MoqAudioConsumer::subscribe` now honors it too".
- "Separate datagram tracks": `append`, `insert`, and the sequence are gone since [#9965](https://github.com/moq-dev/moq/pull/9965), and 0.4.28's call was `append_datagram(MoqFrame) -> u64`. Replace with:
  > ### Separate datagram tracks
  >
  > `MoqTrackProducer::append_datagram` and `MoqTrackConsumer::recv_datagram` are removed. Create a datagram track with `MoqBroadcastProducer::create_datagrams(name, info)` and read one with `MoqBroadcastConsumer::datagrams(name)`. Write with `MoqDatagramProducer::write(MoqDatagram { timestamp, payload })` and read with `MoqDatagramConsumer::recv()`. `MoqDatagram` loses `sequence`: a datagram is keyed by its timestamp, so make each one unique per track (the same timestamp always carries the same payload). `MoqDatagramInfo` has only `priority` and an optional `timescale`. Watch aggregate subscriber priority with `priority()` / `priority_changed(last)`, and handle on-demand datagram tracks with `MoqBroadcastRequests::datagrams()` / `MoqDatagramRequests::requested()`. Stream and datagram tracks of the same name have independent demand and lifetimes.
- "Authored tracks default to a zero max age ([#7729](https://github.com/moq-dev/moq/pull/7729))": `max_age_unlimited` was removed by [#8948](https://github.com/moq-dev/moq/pull/8948), and 0.4.28's field was `max_age_us`, null meaning 5 s. Replace with:
  > ### `MoqTrackInfo.max_age` is required
  >
  > `MoqTrackInfo.max_age_us: Option<u64>` is `max_age: Option<Duration>` with no default: null means no publisher limit (0.4.28 read null as 5 s), and zero serves only the live edge. Pass `Some(Duration::from_secs(5))` to keep 0.4.28's default. A null `MoqTrackInfo` advertises a zero max age. A received track's `info()` reports null when its publisher advertised no limit, so the record republishes unchanged.
- "Snapshot consumers subscribe themselves at a zero delay ([#7736](https://github.com/moq-dev/moq/pull/7736))": the third argument is a config since [#8907](https://github.com/moq-dev/moq/pull/8907), and 0.4.28's constructor was `MoqBroadcastConsumer::subscribe_json_snapshot`. Replace the first sentence with: "`MoqBroadcastConsumer::subscribe_json_snapshot` is `MoqJsonSnapshotConsumer::new(broadcast, name, config)`, where `config` is an optional `MoqJsonSnapshotConsumerConfig { priority, delay }` (null for priority 0 and a zero delay). It subscribes to the track itself; a refused subscription fails the first read." Keep the rest.
- "Viewer targets are bounded ([#7090](https://github.com/moq-dev/moq/pull/7090))": drop. `MoqViewers` and `MoqViewer` are new since 0.4.28, so only the new `MoqError::OutOfRange` variant matters, which "Errors" below covers.
- "`MoqVideoInit.lower` takes either producer kind ([#7699](https://github.com/moq-dev/moq/pull/7699))": drop. 0.4.28's `MoqVideoInit` had no `lower`, so the field is additive. The rename of 0.4.28's `MoqMediaProducer` object is in "Media lives in a `media` namespace".
- "JSON writes take a broadcast-clock timestamp ([#7691](https://github.com/moq-dev/moq/pull/7691))": 0.4.28's writes took no timestamp at all. Replace the first sentence with: "`MoqJsonSnapshotProducer::update(value)` and `MoqJsonStreamProducer::append(value)` take a required `MoqTimestamp`, as do the new `MoqJsonWindowProducer::push` and `pop`." Keep the rest.
- "Subscriptions take a `MoqDelay` ([#7697](https://github.com/moq-dev/moq/pull/7697))": a `main`-only step. Replace with one net subscription entry ([#5732](https://github.com/moq-dev/moq/pull/5732), [#5929](https://github.com/moq-dev/moq/pull/5929), [#6074](https://github.com/moq-dev/moq/pull/6074), [#6142](https://github.com/moq-dev/moq/pull/6142), [#7077](https://github.com/moq-dev/moq/pull/7077), [#7403](https://github.com/moq-dev/moq/pull/7403), [#7697](https://github.com/moq-dev/moq/pull/7697), [#8638](https://github.com/moq-dev/moq/pull/8638), [#9190](https://github.com/moq-dev/moq/pull/9190), [#9265](https://github.com/moq-dev/moq/pull/9265), [#9719](https://github.com/moq-dev/moq/pull/9719)):
  > ### Subscriptions take a delay and ranges
  >
  > `MoqSubscription { priority, max_age_us, group_start, group_end }` is `MoqSubscription { delay, ranges }`:
  >
  > - `delay: MoqDelay { min, max }`, both `Option<Duration>`. `max` replaces `max_age_us`: how late a non-latest group may fall before it is skipped, null for no subscriber limit. 0.4.28's default `max_age_us: 0` is `max: Some(Duration::ZERO)`. `min` is the target latency: a range with no start joins live that far behind the edge (zero is the latest group), and null reaches back as far as `max` allows. A missing group is waited for up to `max`. Start from `moq_subscription_defaults()`.
  > - `ranges: Option<Vec<MoqRange>>`, null for one range with no start, which `delay` places, and an empty list for nothing. `MoqRange { start, end, priority, order }` takes `Option<MoqTimestamp>` times, unscaled keys in the track's timescale (`MoqTimestamp::unscaled(key)`): `group_start: Some(g)` is `start: Some(MoqTimestamp::unscaled(g))`, and the exclusive `group_end: Some(e)` is the inclusive `end: Some(MoqTimestamp::unscaled(e - 1))`, dropping the range when `e` is 0. A scaled timestamp fails with `TimestampMismatch`. A count of groups back has no replacement: name the group by its start.
  > - `priority` moves onto each `MoqRange`, as an `i8` (see "Priorities are signed"), next to the new `order`. Before moq-lite-07 the publisher sends every range at the highest priority any range asks.
  >
  > A subscription now reads only the groups its own ranges cover. `MoqTrackConsumer::update(subscription)` returns `Result<(), MoqError>`, failing with `TimestampMismatch` on a time an untimed track can't serve.
- "`MoqTransport::Iroh` is removed ([#7345](https://github.com/moq-dev/moq/pull/7345))": fold "`MoqTransport` gains `WebTransport`" and the later variants in. Replace with:
  > ### `MoqTransport` variants
  >
  > `MoqTransport` loses `Iroh` and gains `WebTransport`, `Unknown`, and `Tls`, and its variants renumber: regenerate the bindings and rebuild the native library together. Drop the `Iroh` arm and add the new ones to an exhaustive match. A WebTransport session reports `WebTransport`, so `Quic` now means raw QUIC only, and a `tls://` stream session reports `Tls`, not `Tcp`.
- "Announcement captures are required ([#7484](https://github.com/moq-dev/moq/pull/7484))": drop. [#9800](https://github.com/moq-dev/moq/pull/9800) removed captures; "Announcements are a listing" covers it.
- "Decoder outputs take a `MoqDelay` ([#7311](https://github.com/moq-dev/moq/pull/7311))": 0.4.28's field was `max_age_us`, and `max_delay` and the audio playout `delay` never shipped. Replace with:
  > ### Decoder outputs take a `MoqDelay`
  >
  > `MoqAudioDecoderOutput.max_age_us` is `delay: Option<MoqDelay>` plus `estimate: bool` (default `true`), and `MoqVideoDecoderOutput.max_age_us` is `delay: Option<MoqDelay>`. `max` (null for no limit) is the old `max_age_us`; `min` is the playout delay, where a cold join starts. A null `delay` is zero for both. A fixed audio playout delay `d` is `delay: MoqDelay { min: Some(d), max }` with `estimate: false`; with `estimate` it floors the estimate instead. Both records gain an optional `start: MoqDecodeStart` (`Oldest` by default, `Latest` to skip a backlog).
- "Compression moves to the track": names `MoqFlate*`, which never shipped; 0.4.28 had the binary producers and a `compression` flag on the JSON configs. Replace with:
  > ### Compression moves to the track
  >
  > `MoqBroadcastProducer::publish_binary_snapshot` / `publish_binary_stream`, `MoqBinarySnapshotProducer`, `MoqBinaryStreamProducer`, and `MoqBinaryConfig` are removed: publish opaque bytes on a `MoqTrackProducer` from `publish_track`, one group per value or per stream.
  > `MoqJsonSnapshotConfig.compression` and `MoqJsonStreamConfig` are removed: set `compression: Some(MoqCompression::deflate())` on the `MoqTrackInfo` you publish the track with. Consumers read a compressed track like a plain one.
- "Paths with an empty segment are refused ([#6648](https://github.com/moq-dev/moq/pull/6648))": replace "such as `MoqOriginProducer::create_broadcast` and `MoqOriginConsumer::request`" with "such as `MoqOriginProducer::route` and `MoqOriginConsumer::request`".
- "Request handlers are `requests()` ([#6752](https://github.com/moq-dev/moq/pull/6752))": the origin handler is `claim` and the track handler's methods changed. Replace with:
  > ### Request handlers are `requests()`
  >
  > `MoqBroadcastProducer::dynamic()`, `MoqTrackProducer::dynamic()`, and `MoqTrackRequest::dynamic()` are `requests()`, returning `MoqBroadcastRequests` and `MoqTrackRequests`. `MoqBroadcastRequests::requested_track()` returns `Option<Arc<MoqTrackRequest>>`, null at the end instead of `Closed`. `MoqTrackRequest::abort(code)` is `reject(code)`. The origin's handler is `MoqOriginProducer::claim` (see "Publishing goes through one `MoqRoute` handle"), and the track's is a fill (see "Track requests hand out fills").
- "Decoders read gaps and ends": the fields are `MoqTimestamp`s, and the media consumer changed the same way ([#6923](https://github.com/moq-dev/moq/pull/6923)). Replace with:
  > ### Decoders read gaps and ends
  >
  > `MoqAudioConsumer::next` returns `MoqAudioRead`, `MoqVideoConsumer::next` returns `MoqVideoRead`, and `MoqMediaTrackConsumer::next` returns `MoqMediaRead`, instead of a bare frame. Take the frame from the `Frame { frame }` variant where you used the return value before. `Gap { timestamp, duration }` marks lost media and `End { end }` where the publisher stopped its encoder; what follows either does not continue what came before, so restart playback there, or skip them to keep the old behavior. `None` still means the track ended.
- "`MoqClientConfig` gains `tokens`": drop; `MoqClientConfig` is new since 0.4.28, and "Clients and servers take a config record" lists its fields.
- "Durations are typed": names fields 0.4.28 never had and HEAD no longer has (`keep_alive`, `MoqSubscription.max_delay`, `MoqFetchGroupOptions.max_delay`, `MoqAudioDecoderOutput.max_delay`, `MoqFill::max_delay()`). Replace with:
  > ### Durations are typed
  >
  > Every duration is a UniFFI `Duration` instead of an integer microsecond field, and drops its `_us` suffix: each language receives its own duration type (`timedelta`, `TimeInterval`, `java.time.Duration`, `time.Duration`, Dart `Duration`, C++ `std::chrono` nanoseconds). From 0.4.28: `MoqBackoff.{initial_us, max_us, timeout_us}`, `MoqConnectionStats.rtt_us`, and `MoqTrackInfo.max_age_us` are `initial`, `max`, `timeout`, `rtt`, and `max_age`; `MoqAudioEncoderOutput.frame_duration_us: u32` is `frame_duration: Option<Duration>` (pass null where you passed 0 for the codec's own frame). The subscription and decoder `max_age_us` fields became `MoqDelay` (see those entries).
  > `MoqTrackConsumer::info()` no longer fails.
  > A duration handed out saturates at `i64::MAX` nanoseconds (about 292 years), so C, C++, and Go hold every value.
- "Connection state": overturned by [#9979](https://github.com/moq-dev/moq/pull/9979) (`connect` waits for the first session again) and [#8478](https://github.com/moq-dev/moq/pull/8478) (the first dial is not retried). Replace with:
  > ### Connection state
  >
  > `MoqSession::status()` (`MoqConnectionStatus`) and `epoch()` are replaced by `state()`, a `MoqConnectionState { revision, connects, phase }`, and `state_changed(after)`, which waits for a revision past `after`. `MoqConnectionPhase` is `Connecting`, `Connected { version }`, `Disconnected`, `Migrating { version }`, or `Closed`, each carrying the last `failure`. `connects` is the old `epoch()`.
  > `MoqClient::connect` still resolves once the first session is established, but the first dial is no longer retried: it returns the dial's error, or a relay's refusal of the credential, so an app started before its relay is reachable calls `connect` again. Once established, the session reconnects with `MoqBackoff` as before.
- "Exact encoder rates and publication options": the producers are `new` / `open` since [#5694](https://github.com/moq-dev/moq/pull/5694) and [#9920](https://github.com/moq-dev/moq/pull/9920). Replace "Producers now take `(catalog, options)`" with "`MoqAudioProducer::new` and the async `MoqVideoProducer::open` take `(catalog, options)`". Keep the rest.
- "`announce` takes a `MoqAnnounceRoute`": drop. `MoqAnnounceRoute` never shipped; "Publishing goes through one `MoqRoute` handle" covers the move from `announce(MoqRoute)`.
- "A broadcast reference waits for its sibling's announcement (#6254)": keep, adding: "`MoqBroadcastConsumer::resolve(reference)` takes the catalog `MoqRendition` instead of its reference string."
- "JSON snapshot `delta_ratio` is `deltas`": `refresh` is a record since [#9054](https://github.com/moq-dev/moq/pull/9054). Replace "`MoqTrackInfo::refresh` (`Some(8)` matches the old default)" with "`MoqTrackInfo.refresh` (`MoqTrackRefresh { ratio: Some(8), interval: None }` matches the old default)".
- "Priorities are signed (#6142)": `MoqSubscription.priority` moved to `MoqRange.priority` ([#9719](https://github.com/moq-dev/moq/pull/9719)) and `MoqGroupRequest` is `MoqFill`. Replace the first line with: "`MoqTrackInfo.priority`, `MoqFetchGroupOptions.priority`, and the subscription priority (now `MoqRange.priority`) are `i8`, higher first, and 0 is the unset midpoint; `MoqGroupRequest::priority()` is `MoqFill::priority()`." Keep the rest.
- "`request` and `follow` name the two resolutions ([#7193](https://github.com/moq-dev/moq/pull/7193), [#7489](https://github.com/moq-dev/moq/pull/7489))": the argument is an identity since [#9720](https://github.com/moq-dev/moq/pull/9720). Replace with:
  > Rename `MoqOriginConsumer::request_broadcast(path)` to `request(path, identity)`, `announced_broadcast(path)` to `follow(path, identity)`, and `MoqAnnouncedBroadcast` to `MoqFollowing`.
  > `identity` is an `Option<Arc<MoqIdentity>>` (parse one with `MoqIdentity::parse(text)`), defaulting to null in every generated binding, which accepts whichever stream serves the path; pass one to refuse every other.
  > `request` resolves one stream: it retries as the routes covering the path change, and fails with `MoqError::Unroutable` only once discovery has synced with no covering route. `follow` hands out each stream that serves the path in turn.
- "`MoqContainerFormat::Fmp4` unwraps to Legacy (#6250)": `MoqContainerFormat::Cmaf` was removed again by [#6449](https://github.com/moq-dev/moq/pull/6449), and the formats are objects ([#9359](https://github.com/moq-dev/moq/pull/9359)). Replace with:
  > A container import with `MoqContainerFormat::fmp4()` now publishes one Legacy frame per sample instead of one CMAF frame per fragment. The bindings have no CMAF passthrough; republish CMAF through the Rust `moq_mux::container::fmp4::Import::with_cmaf(true)` or `moq import fmp4 --cmaf`.
- "Catalog references carry their instance": [#9807](https://github.com/moq-dev/moq/pull/9807) removed the catalog identity. Replace with:
  > ### `resolve` takes a catalog rendition
  >
  > `MoqBroadcastConsumer::resolve` takes the catalog `MoqRendition` instead of its `reference`, and reads the reference from it.
- "Timestamps stop at 2^61 - 1 microseconds (#6168)": `timestamp_us` and `MoqAnchor::Time` are gone. Replace with: "A `MoqTimestamp` input fails with `MoqError::TimeOverflow` past a `value` of `2^61 - 1`, the most moq-lite-05/06 can carry. A received timestamp past it fails the group as a malformed track. Clamp timestamps you build from unbounded input."
- "A claim answers by publishing (#5678)": drop. `prepare()` and `MoqBroadcastPrepared` never shipped; "Publishing goes through one `MoqRoute` handle" covers `MoqBroadcastRequest::route` and `serve`.
- "Anchors can name a time (#6074)": drop. `MoqAnchor` is gone ([#9265](https://github.com/moq-dev/moq/pull/9265)); the `update` result is in "Subscriptions take a delay and ranges".
- "JSON consumers return `MoqJsonValue` (#5677)": replace "`MoqJsonValue { value, timestamp_us }` instead of a string; `timestamp_us` is null when untimed" with "`MoqJsonValue { value, timestamp }` instead of a string, with a `MoqTimestamp`"; drop "Timestamps are rounded down to a whole microsecond".
- "Ranges filter reads (#5929)": drop, folded into "Subscriptions take a delay and ranges".
- "Track demand reports the wanted group (#5930)": `wanted()` returns `bool` since [#9054](https://github.com/moq-dev/moq/pull/9054). Replace with:
  > ### Track demand reports whether it is wanted
  >
  > `MoqTrackDemand::is_used`, `used`, and `unused` are gone, as are `used()` and `unused()` on `MoqTrackProducer`. `wanted()` returns whether anyone subscribes, and `wanted_changed()` waits for it to change (the first call returns at once). Loop on `wanted_changed()` until it returns true where you awaited `used()`, and false where you awaited `unused()`. A subscriber asking for a new group is `refresh()`, which `MoqTrackInfo.refresh` (`MoqTrackRefresh { ratio, interval }`) configures; read it as a consumer with `MoqTrackConsumer::refresh()`.
- "`MoqCongestionControl` gained `None` (#5926)": drop. 0.4.28 had no congestion control setting; "Clients and servers take a config record" covers `MoqQuicConfig.congestion_control`, whose choices are `MoqCongestionControl::bbr()`, `cubic()`, and `unlimited()` ([#8850](https://github.com/moq-dev/moq/pull/8850), [#8944](https://github.com/moq-dev/moq/pull/8944)).
- "Key logging is opt-in (#5907)": replace "Set `MoqQuicConfig::keylog` to `true`" with "Set `MoqQuicConfig.keylog` to `Some(true)`".
- "OpenH264 is a build feature (#5771)": keep, and add [#8851](https://github.com/moq-dev/moq/pull/8851)'s note: "The `audio` and `video` features are removed: every build carries both codecs, so delete them from `features = [...]`."
- "Subscriptions carry group ranges (#5732)": drop, folded into "Subscriptions take a delay and ranges".
- "`available()` waits for the next publisher instance (#5700)": drop, folded into "Announcements are a listing".
- "A timed track refuses a group that rewinds (#5803)": replace with: "On a timed track, `write_frame` on a `MoqTrackProducer` or `MoqGroupProducer`, and `append_group` / `create_group`, fail with a `MoqError::Protocol` of kind `TimestampMismatch` when a group's first frame starts before a lower group's or after a higher one's, or when a frame is stamped below the frame before it in its group ([#9794](https://github.com/moq-dev/moq/pull/9794)). A publisher whose timeline restarts publishes a new broadcast instead."
- "Native codecs have audio and video namespaces (#5694)": fields and constructors changed again ([#8121](https://github.com/moq-dev/moq/pull/8121), [#9920](https://github.com/moq-dev/moq/pull/9920), [#9923](https://github.com/moq-dev/moq/pull/9923)). Replace with:
  > ### Native codecs have audio and video namespaces
  >
  > `MoqBroadcastProducer::encode_audio` is `MoqAudioProducer::new(catalog, options)` and `encode_video` is the async `MoqVideoProducer::open(catalog, options)`, taking the broadcast's `MoqMediaCatalogProducer`. `MoqVideoProducer`'s `write`, `cut`, `set_bitrate`, and `finish` are async: await each before the next, and drop frames a capture callback produces while a call is in flight (`MoqError::Busy`).
  > `MoqBroadcastConsumer::decode_audio` / `decode_video` are `MoqAudioConsumer::subscribe` / `MoqVideoConsumer::subscribe`, taking the broadcast first, then the catalog ID and rendition.
  > The producers' `name()`, `used()`, and `unused()` are gone; read subscriber state through `demand()`. `reset_epoch()` is `reanchor()`.
  > `MoqVideoEncoderOutput.gop: Option<u32>` (frames) is `join: Option<Duration>`, the group duration: `gop: Some(60)` at 30 fps is `join: Some(Duration::from_secs(2))`; zero is refused. `kind: MoqVideoEncoderKind` is `backend: MoqVideoEncoderBackend`, with the same variants.
  > `MoqVideoCodec` and `MoqVideoPixelFormat` are objects (`MoqAudioCodec` already was): `MoqVideoCodec::H264` is `MoqVideoCodec::h264()`, `MoqVideoPixelFormat::Rgba` is `MoqVideoPixelFormat::rgba()`.
  > Codec-only `MoqAudioEncoder::new` and the async `MoqVideoEncoder::open` encode without publishing.
  >
  > ```rust
  > let catalog = MoqMediaCatalogProducer::new(broadcast)?;
  > let video = MoqVideoProducer::open(&catalog, MoqVideoProducerOptions { input, output, track: None, bandwidth: None, lower: None }).await?;
  > let frames = MoqVideoConsumer::subscribe(&consumer, id, rendition, decoder).await?;
  > ```
- "Announcements are flat events with a restart (#4266, #4384, #5087)": drop, folded into "Announcements are a listing".
- ""Epoch" means only the publisher epoch (#5146)": `connects()` was replaced by `state()`. Replace with: "`MoqSession::epoch()` is `state().connects`, and `MoqAudioProducer::reset_epoch()` is `reanchor()`."
- "Clients and servers take a config record (#4519)": list the net record shape. Replace with:
  > ### Clients and servers take a config record (#4519)
  >
  > `MoqClient::new()` and `MoqServer::new()` plus their setters are `MoqClient::new(MoqClientConfig)` and `MoqServer::new(MoqServerConfig)`. A value the native side cannot use fails construction with `MoqError::Config`, including a bad bind address that used to fail later as `Bind`.
  >
  > | 0.4.28 setter | Config field |
  > | --- | --- |
  > | `set_bind` | `bind` |
  > | `set_tls_verify(false)` | `tls.insecure: true` |
  > | `set_tls_roots`, `set_tls_system_roots`, `set_tls_fingerprints`, `set_tls_cert`, `set_tls_key` | `tls.roots`, `tls.system_roots`, `tls.fingerprints`, `tls.cert`, `tls.key` |
  > | `set_quic_max_streams` | `quic.max_streams` |
  > | `set_websocket_enabled`, `set_websocket_delay(us)` | `websocket.enabled`, `websocket.delay` |
  > | `set_reconnect(false)` | `once: true` |
  > | `set_backoff` | `backoff` |
  > | `set_publish`, `set_consume` | `publish`, `consume` |
  > | server `set_tls_cert`, `set_tls_key`, `set_tls_generate` | `tls.cert`, `tls.key`, `tls.generate` |
  >
  > New fields: `versions`, `tokens`, `timeout` / `timeout_unlimited`, `race`, `resolution_delay`, `tls.host_name`, `implementation`, and `quic` (`MoqQuicConfig { max_streams, idle_timeout, idle_timeout_unlimited, ping_interval, gso, mtu_discovery, congestion_control, qlog, keylog }`). A zero `timeout`, `quic.idle_timeout`, `quic.ping_interval`, or `quic.max_streams` is refused; use `timeout_unlimited`, `idle_timeout_unlimited`, or null. TLS files are read once at construction rather than reloaded.
  >
  > `MoqBackoff` fields are optional: null takes the default. `max: 0` retries at once and `max_unlimited: true` uncaps the delay. `timeout: 0` gives up at the first failure, and the default (null) now retries forever where 0.4.28 gave up after 10 s of failures: set `timeout: Some(Duration::from_secs(10))` to keep that.
  >
  > A server request's `set_publish` / `set_consume` are arguments to `MoqRequest::accept(publish, consume)`, where null inherits the server's origin. A server whose config sets neither `publish` nor `consume` gives each session its own fresh origin instead of sharing one across sessions: pass one `MoqOriginProducer` as both to share it. `MoqRequest::reject(401)` and `reject(403)` no longer mean unauthorized: call `reject_unauthorized()`. The `subscribe` origin is `consume`.
  >
  > ```rust
  > let client = MoqClient::new(MoqClientConfig {
  > 	tls: MoqClientTls { insecure: true, ..Default::default() },
  > 	consume: Some(origin),
  > 	..Default::default()
  > })?;
  > ```
- "Data tracks wrap a track (#4519)": the snapshot consumer, `MoqFlate*`, and the binary producers changed. Replace the trailing paragraph with: "Likewise `MoqJsonStreamProducer::new(broadcast, track)` and `MoqJsonStreamConsumer::new(track)`; `MoqJsonSnapshotConsumer::new(broadcast, name, config)` subscribes itself. The binary producers have no wrapper: write a `MoqTrackProducer` directly." In the code, add the `MoqJsonSnapshotConfig` argument as is (`config`), unchanged.
- "Media lives in a `media` namespace (#4519)": add the renamed objects and the gap read. Append:
  > The 0.4.28 objects are renamed: `MoqMediaProducer` is `MoqMediaTrackProducer` (`MoqMediaProducer` is now the `Track` / `Stream` enum `MoqVideoInit.lower` takes), `MoqMediaStreamProducer` is `MoqMediaTrackStreamProducer`, `MoqContainerProducer` is `MoqMediaContainerProducer`, `MoqCatalogConsumer` is `MoqMediaCatalogConsumer`, and `MoqMediaConsumer` is `MoqMediaTrackConsumer`. `MoqMediaCatalogConsumer::subscribe(broadcast, delay)` takes a delay: pass zero to read only the newest catalog. It resolves only once the catalog track is confirmed, so a missing catalog fails `subscribe` instead of the first `next()`. `MoqCatalog` gains `timestamp`. `flush(timestamp_us)` and `seek(sequence)` are gone from the media and container producers: write the next frame at its timestamp, and a group starts there. `set_catalog_section` / `remove_catalog_section` are `MoqMediaCatalogProducer::set_section` / `remove_section`.
- "Timestamps are optional": overturned by [#6946](https://github.com/moq-dev/moq/pull/6946) and [#8638](https://github.com/moq-dev/moq/pull/8638) (timestamps are required, the scale optional). Replace with:
  > ### Timestamps are exact
  >
  > Every `timestamp_us: u64` is a `MoqTimestamp { value, scale }`: `MoqFrame`, `MoqMediaFrame`, `MoqDatagram`, `MoqAudioFrame`, `MoqVideoFrame`, and the decoded video frame's `timestamp()`. `timestamp_us: t` is `MoqTimestamp { value: t, scale: Some(1_000_000) }`. `scale` is null on a scale-less (untimed) track, where `value` is the group key: write `MoqTimestamp::unscaled(key)` there.
  > A raw track you publish is untimed by default: a null `MoqTrackInfo.timescale`, or a null `MoqTrackInfo`, no longer selects microseconds. Set `timescale: Some(1_000_000)` to keep 0.4.28's default. `MoqTrackInfo.timescale` is null on a received untimed track.
  > `MoqMediaCatalogProducer::now()` samples the broadcast clock for local-event stamps.
- "Subscriber staleness is `max_delay_us`": drop, folded into "Subscriptions take a delay and ranges" and "Decoder outputs take a `MoqDelay`".
- "`MoqTransport` gains `WebTransport`": drop, folded into "`MoqTransport` variants".
- "Routes have one cost (#4661)": drop, folded into "Publishing goes through one `MoqRoute` handle".
- "Decoded video frames own their surface": the accessors changed. Replace with:
  > `MoqVideoConsumer` frames are `Arc<MoqVideoDecodedFrame>` objects with `timestamp()` (a `MoqTimestamp`), `width()`, `height()`, `pixels(format)`, and `surface()`.
  > `MoqVideoDecoderOutput.format` is gone; set `surface: true` to keep the decoder's native surface, readable as an optional `MoqVideoSurface` (`PixelBuffer` or `Unknown`).
  > Read RGBA with `pixels(MoqVideoPixelFormat::rgba())` instead of `data`.

### Missing notes

#### Groups are created from their first frame ([#9848](https://github.com/moq-dev/moq/pull/9848))

0.4.28's `MoqTrackProducer::append_group()` and `create_group(sequence)` are `append_group(frame)` and `create_group(frame)`, taking the group's first `MoqFrame`: no group exists without one. A group is keyed by its first frame's timestamp, which `MoqGroupProducer::start()` and `MoqGroupConsumer::start()` return (was `sequence()`); on an untimed track write `MoqTimestamp::unscaled(key)`, choosing a key past the newest group. The same rename applies to `MoqMediaGroupConsumer::start()`, `MoqMediaGroupConfig.start`, `fetch_group(name, start)`, and `MoqTrackProducer::finish_at(final_start)`. A start at or before a group the track holds fails with `TimestampMismatch`.

```rust
let group = track.append_group(MoqFrame { payload, timestamp })?;
group.write_frame(next)?;
group.finish()?;
```

#### `MoqMediaGroupConsumer::new` takes a rendition ([#9553](https://github.com/moq-dev/moq/pull/9553))

`MoqContainer` gains `Raw`, `Cts`, and `Unknown`: add arms to an exhaustive match, and skip an `Unknown` rendition (subscribing to it fails with `UnsupportedConfig`). Pass the catalog `MoqRendition`, not its container, to `MoqMediaGroupConsumer::new(group, rendition)`.

#### Errors

`MoqError`, `MoqProtocolKind`, and `MoqTransport` gained and lost variants, so an exhaustive match needs updating and the bindings must be regenerated with the native library:

- `MoqError` loses `Reject` (nothing produced it), `InvalidRoute`, and `InvalidPattern`, and gains `Dropped`, `Expired`, `InvalidPrefix`, `InvalidIdentity`, `Config`, `UnsupportedCatalog`, `UnsupportedConfig`, and `OutOfRange`. A reader of a producer released unfinished gets `Dropped` where 0.4.28 gave `Internal`.
- `MoqProtocolKind` loses `KeyValueFormatting` and `SessionClosed`, and gains `TooManyRequests`, `Expired`, `MalformedAuthToken`, `Unsupported`, `ControlTimeout`, `GroupTooLarge`, and `Skip`. A track or group whose session closed raises `Closed` instead of `Protocol` with `SessionClosed`; `is_shutdown()` covers it. A code with no kind reports `Unknown` with `code` kept, and a session closed with NOT\_SUPPORTED reports code 0x30 instead of 0x1.
- Audio and video errors wrapping a transport, container, or timestamp failure arrive as `Protocol`, `NotFound`, `Closed`, `TimeOverflow`, and so on, instead of `Audio`/`Video`. A catalog whose reference escapes the root fails with `Media` instead of `Mux`, as does setting a reserved catalog section.
- New: `moq_error_retry(err)` returns a `MoqRetry` (`Same`, `Reroute`, `Never`) saying whether to retry a failed call, and `moq_error_is_auth(err)` / `moq_error_is_shutdown(err)` classify it; prefer them to matching kinds.

#### Format selectors are objects ([#9359](https://github.com/moq-dev/moq/pull/9359), [#9129](https://github.com/moq-dev/moq/pull/9129))

`MoqAudioFormat`, `MoqVideoFormat`, `MoqContainerFormat`, `MoqVideoPixelFormat`, `MoqVideoCodec`, and `MoqCompression` are objects built from constructors, comparable with `==` or `name()`: `MoqAudioFormat::Opus` is `MoqAudioFormat::opus()`, `MoqContainerFormat::Fmp4` is `MoqContainerFormat::fmp4()`. The Annex B video formats are `MoqVideoFormat::h264()` and `h265()` (were `Avc3` and `Hev1`). `MoqAudioInit.format`, `MoqVideoInit.format`, and `MoqContainerInit.format` hold an `Arc`.

#### Tracks received over moq-lite-05/06 are untimed ([#9954](https://github.com/moq-dev/moq/pull/9954))

A raw or datagram track received over moq-lite-05/06 arrives untimed: `MoqTrackConsumer::info()` reports a null `timescale`, and each frame and datagram carries `MoqTimestamp::unscaled(key)` (its group key, or a datagram's sequence) instead of the publisher's timestamp. Sessions negotiate moq-lite-06 by default, so this covers default connections. Media in the Legacy, LOC, or CMAF containers carries its own time and is unaffected; `Raw` and `Cts` renditions read the transport timestamp and need moq-lite-07. A scale-less track you publish writes timestamp 0 on moq-lite-05/06.

### Auto-trait changes

- None reported for the UniFFI surface; the api-diff for `moq-ffi (UniFFI)` covers only the generated C++ header, which has no auto traits.

### Disposition

- Covered by `## Unreleased` (after the corrections above): #4094, #4152, #4266, #4384, #4519, #4608, #4661, #4915, #4917, #5087, #5146, #5562, #5677, #5678, #5694, #5732, #5771, #5834, #5845, #5907, #5919, #5926, #5930, #6109, #6142, #6168, #6177, #6244, #6250, #6410, #6432, #6436, #6473, #6487, #6648, #6660, #6720, #6745, #6751, #6752, #6781, #6834, #6946, #7029, #7036, #7046, #7077, #7090, #7193, #7311, #7345, #7403, #7484, #7489, #7597, #7678, #7691, #7697, #7699, #7729, #7736, #7752, #7806, #7847, #7864, #7883, #7942, #8017, #8063, #8088, #8115, #8121, #8204, #8292, #8370, #8375, #8478, #8516, #8638, #8851, #8850, #8944, #8948, #8960, #9029, #9054, #9151, #9190, #9265, #9719, #9720, #9800, #9807, #9876, #9920, #9923, #9965, #9970, #9979, #6171, #6449, #6923, #9228
- Covered by its Impact (FFI names correct, cut copies only its moq-ffi lines): #8391, #8954 (except "`moq_client_defaults()` reports `backoff.timeout` as null", already in the config correction), #8955, #8907, #9908, #9900 (bindings line), #9847 (`MoqTrackConsumer.read_frame` reads past a failed group), #9550 (moq-ffi behavior lines; its `abort_unwanted` removal nets out the two PRs that added it, listed below), #9686 (`MoqGroupProducer::finish_at` additive, local `miss_grace` removed), #9529 (held groups arrive in Group Order)
- Covered by the Missing notes above: #9954, #9848, #8915, #9002, #9553, #9359, #9129, #6612, #6966, #8881 (net `Dropped` behavior is in "Errors")
- No note needed: #4032 (CLI only), #4180 (WebSocket upgrade, internal), #4242 (Rust retention, FFI already optional), #4288 (C package), #4437 (Rust varint codec), #4708 (Rust demand), #4709 (Rust poll transport), #4822 (folded into "Timestamps are exact"), #4826 (CMAF decoder timing, behavior), #4904 (moq-stats), #4916 (announce Live marker, `main`-only), #4973 (AAC channel refusal, Rust), #4982 (datagram fetch, Rust), #5083 (Rust timescale), #5252 (moq-mux export), #5261 (folded into "Error payloads are named"), #5288 (moq-mux reads), #5311 (watch), #5350 (moq-tokio backoff precedence), #5356 (additive `MoqMediaGroupConsumer::new`), #5559 (additive timebase), #5560 (behavior), #5681 (internal clock), #5687 (play), #5711 (QUIC send groups), #5715 (archive), #5727 (C++ naming, generated), #5770 (QUIC datagrams), #5806 (catalog version refusal, Rust), #5871 (QUIC limits), #5872 (QUIC send options), #5878 (receive leases), #6020 (Rust group writer), #6052 (C package), #6054 (folded into "JSON snapshot `delta_ratio` is `deltas`"), #6091 (docs), #6111 (Rust ingest), #6298 (Rust wall time), #6323 (internal threading), #6398 (Rust phantom type), #6409 (Rust credit), #6421 (resource release), #6445 (Rust discovery), #6464 (Rust publication), #6465 (range starts, behavior folded into subscriptions), #6470 (Rust/JS exports), #6475 (Rust decoders), #6476 (C++ generated), #6482 (Rust error), #6496 (Rust request), #6517 (media crates), #6519 (ranges refuse what the wire drops, behavior), #6529 (Rust transport config), #6530 (moq-transport discovery), #6595 (catalog jitter, behavior), #6597 (additive window), #6624 (guide fixes), #6653 (moq-video rename), #6740 (closing a broadcast ends its tracks, behavior), #6744 (Rust/JS exports), #6749 (Rust), #6750 (Rust/JS lifecycle), #6753 (moq-transport drafts dropped, no FFI API), #6760 (moq-mux), #6783 (hang hls records), #6843 (Rust `Path`), #6994 (announce takeover, behavior), #7027 (kio clock), #7037 (path rule, folded into the path entry), #7042 (Rust polls), #7044 (`main`-only publication handles, folded into routes), #7110 (moq-mux), #7156 (Rust consumers), #7172 (Rust names), #7218 (moq-mux clock), #7266 (Rust listing), #7347 (keep-alive derivation, behavior), #7349 (Rust track end), #7360 (moq-tokio), #7449 (`main`-only keep-alive zero), #7475 (WASM build), #7497 (perf), #7607 (Rust async features), #7652 (hang HLS), #7670 (lite-07 wire), #7753 (tests), #7951 (datagram routing), #8007 (Rust transit), #8220 (kio), #8247 (Rust re-exports), #8264 (internal locking), #8265 (Rust Option), #8266 (Rust names), #8269 (Rust media), #8270 (Rust audio), #8276 (Rust Finished), #8293 (Rust routes), #8298 (Rust media), #8303 (wrappers), #8366 (`MoqInstance` never shipped; folded into `MoqIdentity`), #8371 (moq-tokio), #8372 (Rust video), #8395 (Rust Finished), #8444 (`main`-only AUTH), #8458 and #8838 (`MoqRouteInfo.rtt` added and removed on `main`), #8741 and #8772 (sockets, never shipped), #8852 (Rust features), #8853 (`moq_qlog_supported` added and removed on `main`), #8897 and #8906 (`abort_unwanted` added on `main`, removed again on `main`: net zero), #8910 and #9130 (Rust `Ordered`), #8920 (catalog JSON rule), #8928 (folded into "`MoqTransport` variants"), #8938 (Rust JSON), #8941 (libmoq rename), #8946 (Rust Finished), #8951 (hang/moq-mux), #8957 (transport crates), #8959 (Rust names), #8961 (Rust group writes), #8964 (moq-video), #8977 (hang catalog), #9038 (behavior, folded into Connection state), #9150 (Rust returns), #9196 (bindings docs only), #9251 (`MoqGrant` members are prefixes; signatures unchanged), #9281 (moq-mux), #9316 (bindings unchanged), #9362 (Rust non\_exhaustive), #9409 (`MoqDelay` unchanged), #9490 (no FFI change), #9633 (moq-mux), #9794 (folded into "A timed track refuses a group that rewinds"), #9797 (moq-audio/opus), #9875 (moq-mux), #9924 (moq-loc/hang/json/archive; the FFI behavior line is in "Errors"), #9931 (zero spellings, removed again on `main`), #9967 (FFI already took a frame), #8984 (its "`Delay.min` is also the hole wait" is superseded: since #9265 the max is how long a missing group is waited for)
- None 2026-09-28 "fold moq-binary into moq-flate", None 2026-09-28 "name the decoded frame's view surface", None 2026-09-29 "watch track demand through demand() alone": no PR number; covered by "Compression moves to the track", "Decoded video frames own their surface", and "Track demand reports whether it is wanted".

## py/moq-ffi (moq-ffi 0.4.28 -> 0.22)

### Corrections to `## Unreleased`

- "Separate datagram tracks": `append` / `insert` are `write` since [#9965](https://github.com/moq-dev/moq/pull/9965). Replace "write with `append` / `insert`" with "write with `write(MoqDatagram(timestamp, payload))`, which carries no sequence".
- "Viewer targets are bounded ([#7090](https://github.com/moq-dev/moq/pull/7090))": drop. `MoqViewers` is new since 0.4.28; the new `MoqError.OutOfRange` variant is in the moq-ffi guide's "Errors".

### Missing notes

- None; the guide defers to the moq-ffi guide.

### Auto-trait changes

- None.

### Disposition

- Covered by `## Unreleased` ("Follow the core API migration guide" points at the moq-ffi guide): #4519, #4822, #5560, #5771, #6091, #6244, #6410, #6432, #6473, #6487, #6624, #6946, #7044, #7090, #7193, #7806, #7847, #8948, #9920

## kt/moq-ffi (dev.moq:moq-ffi 0.4.28 -> 0.22)

### Corrections to `## Unreleased`

- "Separate datagram tracks": replace "write with `append` / `insert`" with "write with `write(MoqDatagram(timestamp, payload))`, which carries no sequence" ([#9965](https://github.com/moq-dev/moq/pull/9965)).
- "Viewer targets are bounded ([#7090](https://github.com/moq-dev/moq/pull/7090))": drop. `MoqViewers` is new since 0.4.28; `MoqException.OutOfRange` is in the moq-ffi guide's "Errors".

### Missing notes

#### Published on maven.moq.dev ([#9905](https://github.com/moq-dev/moq/pull/9905))

`dev.moq:moq-ffi` 0.22 publishes only to `https://maven.moq.dev`; versions through 0.4.27 stay on Maven Central. Add the repository, scoped to the group:

```kotlin
repositories {
    exclusiveContent {
        forRepository { maven("https://maven.moq.dev") }
        filter { includeGroup("dev.moq") }
    }
    mavenCentral()
}
```

#### Android requires API 26 ([#9908](https://github.com/moq-dev/moq/pull/9908))

The Android AAR requires Android 8.0 (API 26): raise the app's `minSdk` to 26, or stay on 0.4. The AAR no longer bundles `libc++_shared.so`; an app whose own native code links `c++_shared` packages it itself, as AGP does for an app with C++ sources.

### Auto-trait changes

- None.

### Disposition

- Covered by `## Unreleased`: #4519, #6091, #6244, #6410, #6432, #6473, #6487, #6624, #7090, #7847
- Covered by the Missing notes above: #9905, #9908

## py/moq-rs (moq-rs 0.5.2 -> 0.22)

Published: 0.5.2 on `origin/release` (`py/moq-rs/pyproject.toml`); HEAD says 0.6.0, the cut sets 0.22. 0.5.2 re-exported most moq-ffi records unchanged at the top level (`moq.Subscription` was `MoqSubscription { priority, max_age_us, group_start, group_end }`, `moq.TrackInfo` was `MoqTrackInfo { priority, max_age_us, timescale }`, `moq.Frame` was `MoqFrame { payload, timestamp_us }`, `moq.Backoff` was `MoqBackoff { initial_us, multiplier, max_us, timeout_us }`). Like the moq-ffi guide, `## Unreleased` is a `main` changelog; every correction below is net from the 0.5.2 source (`git show origin/release:py/moq-rs/moq/...`).

### Corrections to `## Unreleased`

- "`Fill.wanted_changed()` waits for a reader to pick up the group served before": `Fill` is new since 0.5.2. Replace with:
  > ### Track requests hand out fills
  >
  > `TrackDynamic` is `TrackRequests` (from `TrackProducer.requests()` or `TrackRequest.requests()`), and `await requested_group()` returning a `GroupRequest` is `await requested_fill()` returning `Fill | None`, `None` once the track ends; `async for` iterates it. A fill names a run of groups readers miss: `start` (a `moq.Position` with `group` and `frame`), the exclusive `end`, `priority`, and `order`.
  >
  > - `GroupRequest.sequence` is the key you pass to `Fill.accept(start)`, which returns the `GroupProducer`; on a timed track, frame 0 must be stamped at `start`.
  > - `GroupRequest.abort(code)` for a missing group is `Fill.drop_groups(start, end)`.
  > - Serve a fill by looping on `await wanted_changed()` until it returns `None`, accepting one group per call: it returns the next group only once every group the fill accepted reached a reader, so the handler writes at its fastest reader's pace. `wanted()` returns at once. Serve the fills you take in their own tasks, since each waits on its own readers.
- "Socket sessions": drop the first paragraph (sockets never shipped; [#9029](https://github.com/moq-dev/moq/pull/9029) removed them), retitle it "`GroupProducer.ready` paces a writer", and drop "; a `TcpStream` producer needs it to behave like TCP".
- "Announcements are a listing of present and absent paths": the `AnnounceEventStart`/`Update`/`End`/`Restart`/`Takeover` events never shipped. Replace with:
  > ### Announcements are a listing of present and absent paths
  >
  > `AnnounceConsumer` yields `moq.AnnounceEvent` instead of `AnnounceUpdate`: `AnnounceEventPresent` where `update.active` was true and `AnnounceEventAbsent` where it was false, each carrying a `moq.Announce` as `announce`, with `prefix` and `route` (a `moq.RouteInfo`). `captures` is gone: derive it from `prefix`.
  >
  > `announced(prefix, *, filter=...)` loses `filter`: the prefix scopes the listing. A prefix with a leading, trailing, or doubled `/`, or any `*`, raises `Error.InvalidPrefix`, so `"live/"` becomes `"live"`, and a prefix outside the session's scope raises `Error.Unauthorized` instead of listing nothing. Another stream taking a path over keeps it present and is not listed, nor is a route's cost changing: hold `follow(path)` to see each stream in turn.
- "`Following.available()` returns `None` once the path goes offline": replace "when following an `instance`" with "when following an `identity`". Keep the rest; `Following` is 0.5.2's `AnnouncedBroadcast` (see "`request` and `follow` name the two resolutions").
- "Publishing goes through one `Route` handle": names `route_prefix`, `Publication`, `OriginRequests`, `BroadcastPrepared`, `AnnounceRoute`, and `instance`, none of which 0.5.2 or HEAD has. Replace with:
  > ### Publishing goes through one `Route` handle
  >
  > - `OriginProducer.create_broadcast(path)` and `Client.create_broadcast(path)` are `route(path, *, hidden=False, cost=0, identity=None, epoch=0)`, returning a `moq.Route`; fill its `broadcast`. `Server.create_broadcast` is gone: see "Clients and servers take config records".
  > - `BroadcastProducer.announce(route)` and `unannounce()` are `Route.announce()` and `withdraw()`; re-price with `set_cost(cost)`. A route is visible at once unless `hidden=True`: pass it and call `announce()` after filling the catalog to keep the old create-then-announce order.
  > - `OriginProducer.dynamic(prefix, route)` and `OriginDynamic` are `claim(prefix, *, hidden, cost, identity, epoch)` and `moq.Claim`. `await requested_broadcast()` is `await requested()`, which returns `None` once the claim is retracted or the origin closes; `update(route)` is gone, use `set_cost`, `announce`, and `withdraw`.
  > - `BroadcastRequest.accept(broadcast)` is `route(...)`, returning a `Route` for the requested path (pass `hidden=True` to fill it first, then `announce()`), or `serve(consumer)` to answer with a `BroadcastConsumer` you already hold.
  > - `Route.identity` and `Claim.identity` are the stream's `moq.Identity`, minted at creation and kept across `withdraw()` and `announce()`. Pass a stable `identity=` only for a publisher that continues its group starts across restarts, raising `epoch` on each.
  >
  > Hold the `Route` (or `Claim`) while the broadcast should stay announced: dropping or cancelling it retracts it, while `broadcast.close()` still ends both.
  >
  > `moq.Route` now names the handle. 0.5.2's `Route` record (`hops`, `cost`, `cold`, `anonymous`), which `AnnounceUpdate.route` reported, is `moq.RouteInfo` (`cost`, `identity`, `available`).
- "Catalog renditions carry their warmup ([#7864](https://github.com/moq-dev/moq/pull/7864))": [#8960](https://github.com/moq-dev/moq/pull/8960) removed the video warmup. Replace "`Video` and `Audio` gain `warmup`" with "`moq.media.Audio` gains `warmup`", and "`TrackConsumer` and the audio and video consumers" with "`moq.media.TrackConsumer` and `moq.audio.Consumer`".
- "Separate datagram tracks": `append`, `insert`, and `insert_datagram` never shipped, and the sequence is gone ([#9965](https://github.com/moq-dev/moq/pull/9965)). Replace with:
  > ### Separate datagram tracks
  >
  > `TrackProducer.append_datagram(payload, timestamp_us)` and `TrackConsumer.recv_datagram()` are removed. Create a datagram track with `broadcast.create_datagrams(name, info)` and read one with `consumer.datagrams(name)`. Write with `DatagramProducer.write(payload, timestamp)`, which returns nothing: a datagram has no sequence and is keyed by its `moq.Timestamp`, so make each one unique per track. `moq.Datagram` is `(timestamp, payload)`. `DatagramConsumer` supports `await recv()` and `async for`. `DatagramInfo` holds only `priority` and an optional `timescale`. Demand is `priority()` / `await priority_changed(last)`; on-demand handlers come from `broadcast.requests().datagrams()`. Stream and datagram tracks of the same name are independent.
- "Authored tracks default to a zero max age ([#7729](https://github.com/moq-dev/moq/pull/7729))": 0.5.2's field was `max_age_us`, `None` meaning 5 s. Replace with:
  > `TrackInfo.max_age_us` is `max_age: timedelta | None`, defaulting to `timedelta(0)`: a bare `TrackInfo()` and an omitted one advertise a zero max age, serving only the live edge, where 0.5.2 kept 5 s. `None` means no publisher limit. Pass `max_age=timedelta(seconds=5)` to keep the old default.
- "Snapshot consumers subscribe themselves at a zero delay ([#7736](https://github.com/moq-dev/moq/pull/7736))": 0.5.2 had `BroadcastConsumer.subscribe_json_snapshot`. Replace the first two sentences with: "`await broadcast.subscribe_json_snapshot(name)` is `moq.json.SnapshotConsumer(broadcast, name, *, priority=0, delay=timedelta(0))`, which subscribes to the track itself; a refused subscription raises from the first read." Keep the rest.
- "Viewer targets are bounded ([#7090](https://github.com/moq-dev/moq/pull/7090))": drop. `Viewers` is new since 0.5.2; `Error.OutOfRange` is in "Errors" below.
- "`VideoInit.lower` takes either producer kind ([#7699](https://github.com/moq-dev/moq/pull/7699))": drop. 0.5.2 had no `lower`, and `moq.media.VideoInit(lower=...)` takes either producer directly.
- "JSON writes take a broadcast-clock timestamp ([#7691](https://github.com/moq-dev/moq/pull/7691))": 0.5.2's writes took no timestamp. Replace "instead of an optional `timestamp=` keyword" with "where 0.5.2 took none", and "`json.WindowProducer.push(value, timestamp)` / `pop(count, timestamp)`" with "the new `json.WindowProducer.push` / `pop`".
- "Subscriptions take a `Delay` ([#7697](https://github.com/moq-dev/moq/pull/7697))": `max_delay` and `media.Delay` never shipped. Replace with one net entry ([#5732](https://github.com/moq-dev/moq/pull/5732), [#7077](https://github.com/moq-dev/moq/pull/7077), [#7403](https://github.com/moq-dev/moq/pull/7403), [#7697](https://github.com/moq-dev/moq/pull/7697), [#9265](https://github.com/moq-dev/moq/pull/9265), [#9719](https://github.com/moq-dev/moq/pull/9719)):
  > ### Subscriptions take a delay and ranges
  >
  > `Subscription(priority, max_age_us, group_start, group_end)` is `Subscription(delay=Delay(), ranges=None)`:
  >
  > - `delay` is a `moq.Delay(min=None, max=timedelta(0))`. `max` replaces `max_age_us`: how late a non-latest group may fall before it is skipped, `None` for no subscriber limit. A bare `Subscription()` keeps 0.5.2's zero. `min` is the target latency: a range with no start joins live that far behind the edge, and `None` reaches back as far as `max` allows.
  > - `ranges` is `None` for one range with no start, or a list of `moq.Range(start=None, end=None, priority=0, order=None)` whose ends are `moq.Timestamp`s, unscaled keys on an untimed track: `group_start=g` is `Range(start=moq.Timestamp.unscaled(g))`, and the exclusive `group_end=e` is the inclusive `end=moq.Timestamp.unscaled(e - 1)`. A count of groups back has no replacement.
  > - `priority` moves onto each `Range`, signed (see "Priorities are signed").
  >
  > A subscription reads only the groups its own ranges cover. `TrackConsumer.update` raises on a time an untimed track can't serve.
- "Announcement captures are required ([#7484](https://github.com/moq-dev/moq/pull/7484))": drop; [#9800](https://github.com/moq-dev/moq/pull/9800) removed captures.
- "Decoder outputs take a `Delay` ([#7311](https://github.com/moq-dev/moq/pull/7311))": 0.5.2's field was `max_age_us`. Replace the first two lines with: "`AudioDecoderOutput.max_age_us` is `moq.audio.DecoderOutput.delay: Delay` plus `estimate: bool = True`, and `VideoDecoderOutput.max_age_us` is `moq.video.DecoderOutput.delay: Delay`; both default to `Delay()`, a zero max." Keep the rest.
- "Compression moves to the track": `moq.flate` never shipped. Replace with: "The `compression=` keyword of `publish_json_snapshot`, `publish_json_stream`, `subscribe_json_snapshot`, and `subscribe_json_stream` is gone with them (see "JSON data tracks wrap a track"): publish the track with `TrackInfo(compression=moq.Compression.deflate())` instead; a consumer reads a compressed track with no option of its own."
- "Request handlers are `requests()` ([#6752](https://github.com/moq-dev/moq/pull/6752))": `OriginRequests` never shipped and the methods changed. Replace with: "`BroadcastProducer.dynamic()`, `TrackProducer.dynamic()`, and `TrackRequest.dynamic()` are `requests()`, returning `BroadcastRequests` and `TrackRequests` (were `BroadcastDynamic` and `TrackDynamic`). `await requested_track()` returns `None` at the end instead of raising. `TrackRequest.abort(code)` is `reject(code)`. `OriginProducer.dynamic` is `claim` (see "Publishing goes through one `Route` handle"), and a track's handler serves fills (see "Track requests hand out fills")."
- "`Allocator` ([#6751](https://github.com/moq-dev/moq/pull/6751))": drop the `Bandwidth.Consumer` sentence (`recv_bandwidth()` is new since 0.5.2), and append [#5845](https://github.com/moq-dev/moq/pull/5845): "`reserve(demand, max_bps)` takes the track's `demand()` instead of the producer."
- "Decoders read gaps and ends": replace with: "`AudioConsumer` is `moq.audio.Consumer` and yields `audio.Read` (`audio.Frame | audio.Gap | audio.End`); `VideoConsumer` is `moq.video.Consumer` and yields `video.Read` (`video.DecodedFrame | video.Gap | video.End`); `MediaConsumer` is `moq.media.TrackConsumer` and yields `media.Read` (`media.MediaFrame | media.Gap | media.End`). Check `isinstance(read, audio.Frame)` (or `video.DecodedFrame`, `media.MediaFrame`) where you used each item as a frame; a `Gap` marks lost media and an `End` where the publisher stopped its encoder, and what follows either does not continue what came before."
- "Audio frame duration is optional": replace "Pass `None` where you passed `timedelta(0)`" with "Pass `None` where you passed `frame_duration_us=0`", and drop "`FetchGroupOptions.max_delay` is a `timedelta` instead of `max_delay_us` microseconds" (`FetchGroupOptions` has only `priority`).
- "Connection state": overturned by [#9979](https://github.com/moq-dev/moq/pull/9979) and [#8478](https://github.com/moq-dev/moq/pull/8478). Replace with:
  > `Session.status()` (`ConnectionStatus`) and `epoch()` are `state()`, a `moq.ConnectionState(revision, connects, phase)`, and `await state_changed(after)`, which waits for a revision past `after`. `moq.ConnectionPhase` is `CONNECTING`, `CONNECTED(version)`, `DISCONNECTED`, `MIGRATING(version)`, or `CLOSED`, each carrying the last `failure`. `connects` is the old `epoch()`.
  > `connect` still returns once the first session is established, but the first dial is no longer retried: it raises the dial's error, or a relay's refusal of the credential, so retry `connect` yourself if the relay may not be up yet. An established session reconnects with `Backoff` as before.
- "Exact encoder rates and publication options": replace "move `track=` from encoder output to `audio.Producer` / `video.Producer`" with "move `track=` from `VideoEncoderOutput` (and `encode_audio`'s `name`) to `audio.Producer(..., track=)` / `video.Producer.open(..., track=)`".
- "Video rendition preference": replace "`moq.media.Video` gains `preference`" with "`moq.media.Video` (0.5.2's `moq.Video`) gains `preference`".
- "`announce` takes an `AnnounceRoute`": drop. `AnnounceRoute` never shipped; "Publishing goes through one `Route` handle" covers `announce(route)`.
- "A broadcast reference waits for its sibling's announcement (#6254)": replace "`BroadcastConsumer.resolve()`" with "`BroadcastConsumer.resolve(id, rendition)`".
- "Media track names belong to the target": append: "`publish_audio(..., track=)` and `publish_video(..., track=)` are `moq.media.TrackProducer.audio(broadcast, init, target=moq.media.Named(name))` and `.video(...)`."
- "JSON snapshot `delta_ratio` is `deltas`": replace "`SnapshotProducer(delta_ratio=...)`" with "`publish_json_snapshot(name, delta_ratio=...)`", and "with a `refresh` ratio" with "with `TrackInfo(refresh=moq.TrackRefresh(ratio=8))`, which matches the old default".
- "Priorities are signed (#6142)": replace "`Subscription.priority`" with "the subscription priority (now `Range.priority`)".
- "`request` and `follow` name the two resolutions": replace "a keyword-only `instance=` to refuse every other publisher instance" with "a keyword-only `identity=` (a `moq.Identity`) to refuse every other stream", and "publisher instance" / "instance" with "stream" in the last sentence.
- "`ContainerFormat.FMP4` unwraps to Legacy (#6250)": `CMAF` was removed again ([#6449](https://github.com/moq-dev/moq/pull/6449)). Replace with: "A container import with `moq.media.ContainerFormat.fmp4()` now publishes one Legacy frame per sample instead of one CMAF frame per fragment. The Python package has no CMAF passthrough; republish CMAF with `moq import fmp4 --cmaf`."
- "Catalog references carry their instance": [#9807](https://github.com/moq-dev/moq/pull/9807) removed the catalog identity. Replace with: "`BroadcastConsumer.resolve(reference)` is `resolve(id, rendition)`, taking the catalog rendition the reference belongs to and reading its `broadcast` from it."
- "Timestamps stop at 2^61 - 1 microseconds (#6168)": replace the first line with: "A `moq.Timestamp` whose `value` passes `2^61 - 1` raises `TimeOverflow`, the most moq-lite-05/06 can carry."
- "A claim answers by publishing (#5678)": drop; `prepare()` never shipped, and "Publishing goes through one `Route` handle" covers `BroadcastRequest.route` and `serve`.
- "Anchors can name a time (#6074)": drop; `Anchor` is gone ([#9265](https://github.com/moq-dev/moq/pull/9265)), covered by "Subscriptions take a delay and ranges".
- "Rebuild the matching raw bindings": drop; `moq-rs` pins its `moq-ffi`, so there is nothing to do.
- "JSON consumers yield `json.Timed` (#5677)": replace "`timestamp` is a `timedelta`, or `None` when untimed" with "`timestamp` is a `moq.Timestamp`", and drop "Timestamps are rounded down to a whole microsecond."
- "Ranges filter reads (#5929)": drop, folded into "Subscriptions take a delay and ranges".
- "Track demand reports the wanted group (#5930)": `wanted()` is a `bool` since [#9054](https://github.com/moq-dev/moq/pull/9054). Replace with: "`TrackDemand.is_used()`, `used()`, and `unused()` are gone, as are `name()`, `used()`, and `unused()` on `TrackProducer`. `wanted()` returns whether anyone subscribes, and `await wanted_changed()` waits for it to change (the first call returns at once): loop until it returns `True` where you awaited `used()`, and `False` where you awaited `unused()`. `await demand.refresh()` waits for a subscriber asking for a new group, configured by `TrackInfo(refresh=moq.TrackRefresh(ratio, interval))`."
- "`CongestionControl` gained `NONE` (#5926)": drop. 0.5.2 had no congestion setting; `QuicConfig(congestion_control=moq.CongestionControl.bbr())` (or `cubic()`, `unlimited()`) is in "Clients and servers take config records".
- "Key logging is opt-in (#5907)": replace "Pass `keylog=True` to `Client`, `connect`, or `Server`" with "Pass `quic=moq.QuicConfig(keylog=True)` to `Client`, `connect`, or `Server`".
- "Subscriptions carry group ranges (#5732)": drop, folded into "Subscriptions take a delay and ranges".
- "`Following.available()` waits for the next publisher instance (#5700)": drop, folded into "`Following.available()` returns `None` once the path goes offline".
- "A timed track refuses a group that rewinds (#5803)": replace "Writing a frame fails" with "`write_frame`, `append_group`, and `create_group` raise", "a lower-sequence group's" with "a lower group's", and add "or when a frame is stamped below the frame before it in its group".
- "Bandwidth reserves a track's demand (#5845)": drop, folded into "`Allocator`".
- "Media subscribe and fetch take a catalog rendition (#5834)": replace the first sentence with: "`await broadcast.subscribe_media(name, track, subscription)` and `await broadcast.fetch_media_group(name, sequence, track, options)` are `await moq.media.TrackConsumer.subscribe(broadcast, id, rendition, *, subscription=None)` and `await moq.media.GroupConsumer.fetch(broadcast, id, rendition, start, *, options=None)`, taking the catalog ID and its `Video` or `Audio` instead of a track name and container, and following the rendition's broadcast and track."
- "Native codecs have `audio` and `video` modules (#5694)": fields and constructors changed again ([#8121](https://github.com/moq-dev/moq/pull/8121), [#9920](https://github.com/moq-dev/moq/pull/9920), [#9923](https://github.com/moq-dev/moq/pull/9923)). Replace with:
  > ### Native codecs have `audio` and `video` modules (#5694)
  >
  > `broadcast.encode_audio(name, input, output)` is `moq.audio.Producer(catalog, input, output, *, track=name, bandwidth=None)`, and `broadcast.encode_video(input, output)` is `await moq.video.Producer.open(catalog, input, output, *, track=None, bandwidth=None, lower=None)`, where `catalog` is `moq.media.CatalogProducer(broadcast)`. Await each `video.Producer` call (`write`, `cut`, `set_bitrate`, `finish`) before the next; a call made while one is in flight raises `Error.Busy`.
  > `broadcast.decode_audio(name, catalog_audio, output)` / `decode_video(...)` are `await moq.audio.Consumer.subscribe(broadcast, id, rendition, output)` / `await moq.video.Consumer.subscribe(broadcast, id, rendition, output=None)`.
  > The producers' `name()`, `used()`, and `unused()` are gone: read subscriber state through `demand()`. `reset_epoch()` is `reanchor()`.
  > `VideoEncoderOutput.gop` (frames) is `join: timedelta | None`, the group duration: `gop=60` at 30 fps is `join=timedelta(seconds=2)`. `kind` is `backend` (`moq.video.EncoderBackend`).
  > `audio.Frame.timestamp` and `video.Frame.timestamp` are `moq.Timestamp`s instead of `timestamp_us`; `audio.EncoderOutput.frame_duration` is a `timedelta`.
  > `moq.audio.Encoder` and `await moq.video.Encoder.open(...)` encode without publishing.
  >
  > ```python
  > catalog = moq.media.CatalogProducer(broadcast)
  > audio = moq.audio.Producer(
  >     catalog,
  >     moq.audio.EncoderInput(format=moq.audio.SampleFormat.F32, sample_rate=48000, channels=1),
  >     moq.audio.EncoderOutput(codec=moq.audio.Codec.opus(), frame_duration=timedelta(milliseconds=20)),
  >     track="audio",
  > )
  > audio.write(moq.audio.Frame(timestamp=moq.Timestamp.from_timedelta(timedelta(0)), data=pcm))
  > ```
- "Announcements are events with a restart": drop, folded into "Announcements are a listing of present and absent paths".
- ""Epoch" means only the publisher epoch (#5146)": replace with: "`Session.epoch()` is `state().connects`, and `AudioProducer.reset_epoch()` is `moq.audio.Producer.reanchor()`."
- "The consume origin is `consume`": the client options nest since [#6507](https://github.com/moq-dev/moq/pull/6507), and servers changed in [#9920](https://github.com/moq-dev/moq/pull/9920). Replace with:
  > ### Clients and servers take config records
  >
  > `Client` and `connect` take moq-ffi's names and nesting:
  >
  > | 0.5.2 keyword | Now |
  > | --- | --- |
  > | `tls_verify=False` | `tls=moq.ClientTls(insecure=True)` |
  > | `tls_roots`, `tls_system_roots`, `tls_fingerprints`, `tls_cert`, `tls_key` | `tls=moq.ClientTls(roots=, system_roots=, fingerprints=, cert=, key=)` |
  > | `max_streams` | `quic=moq.QuicConfig(max_streams=)` |
  > | `websocket_enabled`, `websocket_delay` | `websocket=moq.WebSocketConfig(enabled=, delay=)` |
  > | `reconnect=False` | `once=True` |
  > | `subscribe=` | `consume=` |
  >
  > `bind`, `backoff`, and `publish` are unchanged; `versions`, `tokens`, `timeout`, `timeout_unlimited`, `race`, and `resolution_delay` are new. `Server(subscribe=)` is `Server(consume=)`, and servers take `versions` and `quic`. A value the native side cannot use raises `moq.Error.Config` at construction, including a bad bind address. A zero `timeout`, `QuicConfig.idle_timeout`, `ping_interval`, or `max_streams` is refused: use `timeout_unlimited=True`, `idle_timeout_unlimited=True`, or `None`.
  >
  > `moq.Backoff` fields are `timedelta`s and optional: `initial_us`, `max_us`, and `timeout_us` are `initial`, `max`, and `timeout`, and `None` takes the default. `max=timedelta(0)` retries at once and `max_unlimited=True` uncaps the delay. `timeout=timedelta(0)` gives up at the first failure, and the default (`None`) now retries forever where 0.5.2 gave up after 10 s: pass `timeout=timedelta(seconds=10)` to keep that.
  >
  > A `Server` with neither `publish` nor `consume` gives each session its own origin instead of sharing one, and `Server.create_broadcast` is gone: create `origin = moq.OriginProducer()`, pass `Server(..., publish=origin)` (and `consume=origin` to share what sessions publish), and call `origin.route(...)`. A request's `set_publish` / `set_consume` are `await request.accept(publish=..., consume=...)`, where `None` inherits the server's origin. `await request.reject(401)` and `reject(403)` no longer mean unauthorized: call `await request.reject_unauthorized()`; `reject(code)` takes an application code.
  >
  > ```python
  > async with moq.connect(url, tls=moq.ClientTls(insecure=True), consume=origin) as client:
  >     ...
  > ```
- "JSON data tracks wrap a track": replace the second line with: "Create the track with `broadcast.publish_track(name, info)`, then wrap it: `moq.json.SnapshotProducer(broadcast, track, *, deltas=True)` and `moq.json.StreamProducer(broadcast, track)`. Read with `moq.json.SnapshotConsumer(broadcast, name)` and `moq.json.StreamConsumer(await broadcast.subscribe_track(name))`. Opaque bytes go on the `TrackProducer` directly."
- "Media lives in `moq.media`": replace the example's `moq.media.AudioFormat.OPUS` with `moq.media.AudioFormat.opus()`, and append: "`broadcast.subscribe_catalog()` and `broadcast.catalog()` are `await moq.media.CatalogConsumer.subscribe(broadcast, delay=timedelta(0))` and `await moq.media.catalog(broadcast)`. `set_catalog_section` / `remove_catalog_section` are `moq.media.CatalogProducer(broadcast).set_section` / `remove_section`. `MediaProducer.flush(timestamp_us)` and `seek(sequence)` are gone: write the next frame at its timestamp. `moq.media.Catalog` gains `timestamp`."
- "Container byte streams use `moq.media.ContainerProducer` (#5919)": replace `moq.media.ContainerFormat.FMP4` in the example with `moq.media.ContainerFormat.fmp4()`, and "`BroadcastProducer.publish_container_stream`" with "`BroadcastProducer.publish_container_stream(format)` and `publish_container(format, init)`".
- "Durations are `timedelta`": `Frame` and `Datagram` carry `moq.Timestamp`, not `timedelta`. Replace the first line with: "`Subscription`, `TrackInfo`, `Backoff`, and `ConnectionStats` carry `timedelta`s instead of microsecond integers, dropping the `_us` suffix: `rtt_us` is `rtt` and `Backoff.initial_us` is `initial`. `TrackConsumer.info()` no longer raises." Keep the `TypeError` sentence.
- "Timestamps are optional": overturned by [#6946](https://github.com/moq-dev/moq/pull/6946) and [#8638](https://github.com/moq-dev/moq/pull/8638). Replace with:
  > ### Timestamps are exact
  >
  > Every `timestamp_us` is a `moq.Timestamp(value, scale)`: `Frame`, `Datagram`, `media.MediaFrame`, `audio.Frame`, `video.Frame`, and `video.DecodedFrame.timestamp()`. Build one with `moq.Timestamp.from_timedelta(d)` or `Timestamp(value=t, scale=1_000_000)` for `timestamp_us=t`, and read it with `to_timedelta()`. `scale` is `None` on an untimed track, where `value` is the group key: write `moq.Timestamp.unscaled(key)` there.
  > `write_frame(payload, timestamp_us=0)` on `TrackProducer` and `GroupProducer`, and the media `write_frame`, take a required `timestamp`.
  > A raw track you publish is untimed by default: pass `TrackInfo(timescale=1_000_000)` to keep 0.5.2's microsecond default.
  > `moq.media.CatalogProducer.now()` samples the broadcast clock for local-event stamps.
- "Subscriber staleness is `max_delay`": drop, folded into "Subscriptions take a delay and ranges" and "Decoder outputs take a `Delay`".
- "`Transport` gains `WEB_TRANSPORT`": add the other variants. Replace the first line with: "`moq.Transport` loses `IROH` and gains `WEB_TRANSPORT`, `UNKNOWN`, and `TLS`: a WebTransport session reports `WEB_TRANSPORT`, so `QUIC` now means raw QUIC only and a server that admits only `QUIC` refuses every browser, and a `tls://` stream reports `TLS`, not `TCP`."
- "`stalled` is `enabled` (#4915)": replace "`moq.media.Video.stalled`" with "`moq.Video.stalled` (now `moq.media.Video`)".
- "Routes have one cost (#4661)": drop, folded into "Publishing goes through one `Route` handle".
- "Decoded video frames are objects": replace with: "`moq.VideoDecodedFrame` is `moq.video.DecodedFrame`, whose fields are methods: `timestamp()` (a `moq.Timestamp`), `width()`, `height()`, `pixels(format)`, and `surface()`. `VideoDecoderOutput.format` is gone; set `surface=True` to keep the decoder's native surface. Read `frame.pixels(moq.video.PixelFormat.rgba())` instead of `frame.data`."

### Missing notes

#### Groups are created from their first frame ([#9848](https://github.com/moq-dev/moq/pull/9848))

`TrackProducer.append_group()` and `create_group(sequence)` are `append_group(payload, timestamp)` and `create_group(payload, timestamp)`, taking the group's first frame. A group is keyed by its first frame's timestamp, which `GroupProducer.start` and `GroupConsumer.start` return (was `sequence`); on an untimed track pass `moq.Timestamp.unscaled(key)`, choosing a key past the newest group. The same rename applies to `media.GroupConsumer.start`, `fetch_group(name, start)`, and `TrackProducer.finish_at(final_start)`. A start at or before a group the track holds raises `TimestampMismatch`.

```python
group = track.append_group(payload, timestamp)
group.write_frame(next_payload, next_timestamp)
group.finish()
```

#### Media, audio, and video types live in their modules ([#4519](https://github.com/moq-dev/moq/pull/4519), [#5694](https://github.com/moq-dev/moq/pull/5694), [#9920](https://github.com/moq-dev/moq/pull/9920))

The top-level media names are gone from `moq` and `moq.types`:

| 0.5.2 | Now |
| --- | --- |
| `Audio`, `Video`, `Catalog`, `Container`, `Dimensions`, `VideoHint`, `VideoProperties`, `MediaFrame`, `AudioFormat`, `VideoFormat`, `ContainerFormat` | `moq.media.*`, same names |
| `MediaProducer`, `MediaStreamProducer`, `MediaConsumer`, `MediaGroupConsumer`, `CatalogConsumer`, `ContainerProducer`, `ContainerStreamProducer` | `moq.media.TrackProducer`, `TrackStreamProducer`, `TrackConsumer`, `GroupConsumer`, `CatalogConsumer`, `ContainerProducer` (both) |
| `AudioProducer`, `AudioConsumer`, `AudioFrame`, `AudioCodec`, `AudioSampleFormat`, `AudioEncoderInput`, `AudioEncoderOutput`, `AudioDecoderOutput` | `moq.audio.Producer`, `Consumer`, `Frame`, `Codec`, `SampleFormat`, `EncoderInput`, `EncoderOutput`, `DecoderOutput` |
| `VideoProducer`, `VideoConsumer`, `VideoFrame`, `VideoCodec`, `VideoPixelFormat`, `VideoEncoderInput`, `VideoEncoderOutput`, `VideoEncoderKind`, `VideoDecoderOutput`, `VideoDecodedFrame` | `moq.video.Producer`, `Consumer`, `Frame`, `Codec`, `PixelFormat`, `EncoderInput`, `EncoderOutput`, `EncoderBackend`, `DecoderOutput`, `DecodedFrame` |
| `JsonSnapshotProducer`, `JsonSnapshotConsumer`, `JsonStreamProducer`, `JsonStreamConsumer` | `moq.json.SnapshotProducer`, `SnapshotConsumer`, `StreamProducer`, `StreamConsumer` |
| `AnnouncedBroadcast`, `AnnounceUpdate`, `OriginDynamic`, `BroadcastDynamic`, `TrackDynamic`, `GroupRequest`, `Bandwidth`, `ConnectionStatus` | `Following`, `AnnounceEvent`, `Claim`, `BroadcastRequests`, `TrackRequests`, `Fill`, `Allocator`, `ConnectionState` |

#### Format selectors are objects ([#9359](https://github.com/moq-dev/moq/pull/9359), [#9129](https://github.com/moq-dev/moq/pull/9129))

`media.AudioFormat`, `media.VideoFormat`, `media.ContainerFormat`, `video.Codec`, and `video.PixelFormat` are objects built from class methods and compared with `==` or `name()`: `AudioFormat.OPUS` is `AudioFormat.opus()`, `ContainerFormat.FMP4` is `ContainerFormat.fmp4()`, `VideoPixelFormat.RGBA` is `video.PixelFormat.rgba()`. The Annex B video formats are `VideoFormat.h264()` and `h265()` (were `AVC3` and `HEV1`). `media.Container` gains `RAW`, `CTS`, and `UNKNOWN` ([#9553](https://github.com/moq-dev/moq/pull/9553)): skip an `UNKNOWN` rendition, which raises `UnsupportedConfig` on subscribe.

#### Errors ([#9920](https://github.com/moq-dev/moq/pull/9920), [#9970](https://github.com/moq-dev/moq/pull/9970))

`moq.Error` loses `Reject`, `InvalidRoute`, and `InvalidPattern`, and gains `Dropped`, `Expired`, `InvalidPrefix`, `InvalidIdentity`, `Config`, `UnsupportedCatalog`, `UnsupportedConfig`, and `OutOfRange`; `ProtocolKind` loses `KEY_VALUE_FORMATTING` and `SESSION_CLOSED` and gains `TOO_MANY_REQUESTS`, `EXPIRED`, `MALFORMED_AUTH_TOKEN`, `UNSUPPORTED`, `CONTROL_TIMEOUT`, `GROUP_TOO_LARGE`, and `SKIP`. A reader of a producer released unfinished gets `Dropped` where 0.5.2 gave `Internal`, and a track or group whose session closed raises `Closed` instead of `Protocol` with `SESSION_CLOSED` (`is_shutdown` covers it). New: `moq.retry(err)` returns a `moq.Retry` (`SAME`, `REROUTE`, `NEVER`) saying whether to retry a failed call; prefer it, `is_auth`, and `is_shutdown` to matching variants.

#### Tracks received over moq-lite-05/06 are untimed ([#9954](https://github.com/moq-dev/moq/pull/9954))

Not in this package's input list, but #9954's Impact names `py/moq-rs`. A raw or datagram track received over moq-lite-05/06 arrives untimed: `TrackConsumer.info().timescale` is `None`, and each `Frame` and `Datagram` carries `moq.Timestamp.unscaled(key)` (its group key, or a datagram's sequence) instead of the publisher's timestamp. Sessions negotiate moq-lite-06 by default, so this covers default connections. Media in the Legacy, LOC, or CMAF containers carries its own time and is unaffected.

### Auto-trait changes

- None; api-diff does not cover the Python wrapper.

### Disposition

- Covered by `## Unreleased` (after the corrections above): #9979, #9970, #9965, #9923, #9920, #9876, #9807, #9800, #9720, #9719, #9265, #9190, #9151, #9054, #9038, #8954, #8948, #8944, #8907, #8850, #8478, #8375, #8370, #8293, #8292, #8265, #8121, #8088, #8063, #8017, #7864, #7847, #7806, #7752, #7736, #7729, #7697, #7691, #7678, #7489, #7403, #7311, #7266, #7193, #7077, #7046, #7044, #7036, #6946, #6923, #6752, #6751, #6745, #6720, #6660, #6648, #6507, #6487, #6473, #6445, #6436, #6432, #6410, #6250, #6244, #6171, #6168, #6142, #6054, #5930, #5926, #5919, #5907, #5845, #5834, #5732, #5694, #5678, #5677, #5560, #5261, #5146, #4917, #4915, #4519, #4384, #4266, #4152, #4094
- Covered by the Missing notes above: #9848, #9553, #9359, #9129, #9002, #8915, #8638, #7090
- Covered by its Impact (behavior; the cut copies its Python line): #9847 (reads past a failed group), #9550 (dropping an unwatched producer ends its track cleanly; its `abort_unwanted` removal nets out the two PRs that added it, listed below), #9529 (held groups arrive in Group Order), #6781 (an unwatched reservation reports its would-be share)
- No note needed: #9686 (`GroupProducer.finish_at` is additive), #9409 (Rust Max Age semantics), #9251 (grants are prefixes; signatures unchanged), #9196 (docs), #9029 (sockets never shipped; see the "Socket sessions" correction), #8906 (`abort_unwanted` added and removed on `main`), #8897 (`abort_unwanted` added and removed on `main`), #8853 (qlog support check added and removed on `main`), #8772 (sockets), #8516 (credential handles are new), #8444 (moq-transport AUTH), #8372 (`video.Encoder` is new), #8366 (`instance` never shipped; it is `identity`), #8303 (wrapper internals), #8270 (`audio.Encoder` is new), #8266 (Rust names), #8264 (internal locking), #8204 (`main`-only anchor), #8115 (sockets), #7951 (datagram routing), #7884 (JS sockets), #7883 (sockets; IETF starts), #7753 (tests), #7699 (`lower` is new), #7670 (lite-07 wire), #7484 (captures added and removed on `main`), #7449 (`main`-only keep-alive zero), #7029 (additive rate control), #6994 (takeover behavior, in the listing entry), #6834 (token handles are new), #6753 (moq-transport drafts), #6744 (Rust/JS exports), #6740 (closing a broadcast ends its tracks, behavior), #6624 (guide fixes), #6597 (additive JSON window), #6595 (catalog jitter, behavior), #6519 (ranges refuse what the wire drops, behavior), #6517 (media crates), #6465 (ranges start at a frame 0, behavior), #6177 (tokens are new), #6109 (auth handles are new), #6091 (docs; the "Rebuild the matching raw bindings" entry is dropped), #6052 (C package), #6020 (Rust group writer), #5559 (additive timebase), #5356 (additive media group decode), #4916 (`main`-only Live marker), #4032 (CLI), #8984 (its "`Delay.min` is also the hole wait" is superseded: since #9265 the max is how long a missing group is waited for)

## kt/moq (dev.moq:moq 0.5.3 -> 0.22)

Published: 0.5.3 on `origin/release` (`kt/gradle.properties` `moq.version`) and on Maven Central; HEAD's `moq.version` is 0.5.1, below the published 0.5.3, so the cut must set it (0.22). 0.5.3 is mostly typealiases over the generated `uniffi.moq` records, plus `Moq`, `Server`, `Flows.kt`, and `Durations.kt` (kotlin.time extension properties over the `*Us` fields). Every correction below is net from `git show origin/release:kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/...`.

### Corrections to `## Unreleased`

- "`Fill.wantedChanged()` waits for a reader to pick up the group served before": `Fill` is new since 0.5.3. Replace with:
  > ### Track requests hand out fills
  >
  > `TrackDynamic` is `TrackRequests` (from `TrackProducer.requests()` or `TrackRequest.requests()`), and `requestedGroup()` returning a `GroupRequest` is `requestedFill()` returning `Fill?`, null once the track ends; the `requestedGroups()` flow is `requestedFills()`. A fill names a run of groups readers miss: `start()` (a `Position` with `group` and `frame`), the exclusive `end()`, `priority()`, and `order()`.
  >
  > - `GroupRequest.sequence()` is the key you pass to `Fill.accept(start)`, which returns the `GroupProducer`; on a timed track, frame 0 must be stamped at `start`.
  > - `GroupRequest.abort(code)` for a missing group is `Fill.dropGroups(start, end)`.
  > - Serve a fill by looping on `wantedChanged()` until it returns null, accepting one group per call: it returns the next group only once every group the fill accepted reached a reader, so the handler writes at its fastest reader's pace. `wanted()` returns at once. Serve the fills you take in their own coroutines, since each waits on its own readers.
- "Socket sessions": drop the first paragraph (sockets never shipped; [#9029](https://github.com/moq-dev/moq/pull/9029) removed them), retitle it "`GroupProducer.ready` paces a writer", and drop "; a TCP socket stream's producer needs it to behave like TCP".
- "`Following.available()` returns null once the path goes offline": replace "for a `follow(path, instance)` pinned to an instance, once another instance takes it over" with "for a `follow(path, identity)` pinned to an identity, once another stream takes it over". `Following` is 0.5.3's `AnnouncedBroadcast`.
- "Announcements are a listing": the `AnnounceEventStart`/`End`/`Update`/`Restart`/`Takeover` events never shipped. Replace the first three paragraphs with:

  > `Moq.announcements(config)` and `OriginConsumer.announcements(config)`, flows of `AnnounceUpdate`, are `announced(config).updates()`, a flow of `AnnounceEvent`: `AnnounceEventPresent` where `update.active()` was true and `AnnounceEventAbsent` where it was false, each carrying an `Announce` record as `announce`, with `prefix` and `route` (a `RouteInfo`). `captures()` is gone: derive it from `prefix`.
  > `AnnounceConfig.filter` is removed: `prefix` scopes the listing. A prefix with a leading, trailing, or doubled `/`, or any `*`, throws `MoqException.InvalidPrefix`, so `"live/"` becomes `"live"`, and a prefix outside the session's scope throws `Unauthorized` instead of listing nothing. Another stream taking a path over keeps it present and is not reported, nor is a route's cost changing: hold `follow(path)`, whose `available()` returns each stream in turn.

  Keep the code block.
- "Publishing goes through one `Route`": names `routePrefix`, `Publication`, `OriginRequests`, `BroadcastPrepared`, `AnnounceRoute`, and `instance`, none of which 0.5.3 or HEAD has. Replace with:
  > ### Publishing goes through one `Route`
  >
  > - `OriginProducer.createBroadcast(path)` and `Moq.createBroadcast(path)` are `route(path, RouteOptions())`, returning a `Route`; fill `route.broadcast()`. `Server.createBroadcast` is gone: see "`connect` takes a `ClientConfig`".
  > - `BroadcastProducer.announce(route)` and `unannounce()` are `Route.announce()` and `withdraw()`; re-price with `setCost(cost)`. A route is visible at once unless `RouteOptions(hidden = true)`: set it and call `announce()` after filling the catalog to keep the old create-then-announce order.
  > - `OriginProducer.dynamic(prefix, route)` and `OriginDynamic` are `claim(prefix, RouteOptions())` and `Claim`. `requestedBroadcast()` is `requested()`, returning null once the claim is retracted or the origin closes, and the `requestedBroadcasts()` flow is an extension on `Claim`; cancelling it while it waits retracts the claim. `update(route)` is gone: use `setCost`, `announce`, and `withdraw`.
  > - `BroadcastRequest.accept(broadcast)` is `route(options)`, returning a `Route` for the requested path (create it hidden to fill it first, then `announce()`), or `serve(consumer)` to answer with a `BroadcastConsumer` you already hold.
  > - `RouteOptions(hidden, cost, identity, epoch)` replaces the `Route` record you announced with: `hops` and `anonymous` are gone, and so is `cold`. `Route.identity()` and `Claim.identity()` report the stream's `Identity`, minted at creation and kept across `withdraw` and `announce`.
  >
  > Hold the `Route` (or `Claim`) for as long as the broadcast should stay announced: closing or cancelling it retracts it, while `BroadcastProducer.end()` still ends both. A `BroadcastProducer` alone no longer keeps it announced.
  >
  > The `Route` record that announcements report is `RouteInfo(cost, identity, available)`.
- "Catalog renditions carry their warmup ([#7864](https://github.com/moq-dev/moq/pull/7864))": [#8960](https://github.com/moq-dev/moq/pull/8960) removed the video warmup. Replace "`Video` and `Audio` gain `warmup`" with "`Audio` gains `warmup`", and "`TrackConsumer` and the audio and video consumers" with "`dev.moq.media.TrackConsumer` and `dev.moq.audio.Consumer`".
- "Separate datagram tracks": `append`, `insert`, and `insertDatagram` never shipped, and the sequence is gone ([#9965](https://github.com/moq-dev/moq/pull/9965)). Replace with: "`TrackProducer.appendDatagram(frame)`, `TrackConsumer.recvDatagram()`, and the `TrackConsumer.datagrams()` flow are removed. Create a datagram track with `BroadcastProducer.createDatagrams(name, info)` and read one with `BroadcastConsumer.datagrams(name)`. `DatagramProducer.write(Datagram(timestamp, payload))` returns nothing: `Datagram` loses `sequence` and is keyed by its `Timestamp`, so make each one unique per track. `DatagramConsumer` has `recv()` and the `datagrams()` flow. Use `priority()` / `priorityChanged(last)` for aggregate demand, and `BroadcastRequests.datagrams()` / `DatagramRequests.requested()` for on-demand tracks. `DatagramInfo` has only `priority` and an optional `timescale`."
- "Authored tracks default to a zero max age ([#7729](https://github.com/moq-dev/moq/pull/7729))": `maxAgeUnlimited` was removed by [#8948](https://github.com/moq-dev/moq/pull/8948). Replace with:
  > ### `TrackInfo.maxAge` is required
  >
  > `TrackInfo.maxAgeUs: ULong?` (null meant 5 s) is `maxAge: java.time.Duration?` with no default, so every `TrackInfo(...)` names it: null means no publisher limit, `Duration.ZERO` serves only the live edge, and `Duration.ofSeconds(5)` keeps 0.5.3's default. A null `TrackInfo` advertises a zero max age. A received track's `info()` reports null when its publisher advertised no limit.
- "Snapshot consumers subscribe themselves at a zero delay ([#7736](https://github.com/moq-dev/moq/pull/7736))": 0.5.3 had `BroadcastConsumer.subscribeJsonSnapshot`. Replace the first two sentences with: "`subscribeJsonSnapshot(name, ...)` is `dev.moq.json.SnapshotConsumer(broadcast, name, config)`, where `config` is an optional `SnapshotConsumerConfig(priority, delay)` (null for priority 0 and a zero delay). It subscribes to the track itself; a refused subscription throws from the first read." Keep the rest.
- "Viewer targets are bounded ([#7090](https://github.com/moq-dev/moq/pull/7090))": drop. `Viewers` is new since 0.5.3; `MoqException.OutOfRange` is in "Errors" below.
- "`VideoInit.lower` takes either producer kind ([#7699](https://github.com/moq-dev/moq/pull/7699))": drop. 0.5.3's `VideoInit` had no `lower`.
- "JSON writes take a broadcast-clock timestamp ([#7691](https://github.com/moq-dev/moq/pull/7691))": replace "instead of defaulting to null" with "where 0.5.3 took none", and "`json.WindowProducer.push(value, timestamp)` / `pop(count, timestamp)`" with "the new `json.WindowProducer.push` / `pop`".
- "Subscriptions take a `Delay` ([#7697](https://github.com/moq-dev/moq/pull/7697))": `maxDelay` and `dev.moq.media.Delay` never shipped. Replace with one net entry ([#5732](https://github.com/moq-dev/moq/pull/5732), [#7077](https://github.com/moq-dev/moq/pull/7077), [#7403](https://github.com/moq-dev/moq/pull/7403), [#7697](https://github.com/moq-dev/moq/pull/7697), [#9265](https://github.com/moq-dev/moq/pull/9265), [#9719](https://github.com/moq-dev/moq/pull/9719)):
  > ### Subscriptions take a delay and ranges
  >
  > `Subscription(priority, maxAgeUs, groupStart, groupEnd)` is `Subscription(delay, ranges = null)`, and `delay` has no default: write `Subscription(delay = Delay(min = null, max = maxAge))`, or start from `Subscription.default()` (a zero max) and `copy` it. `Delay.max` replaces `maxAgeUs`: how late a non-latest group may fall before it is skipped, null for no subscriber limit. `Delay.min` is the target latency: a range with no start joins live that far behind the edge, and null reaches back as far as `max` allows.
  > `ranges` is null for one range with no start, or a list of `Range(start, end, priority, order)` whose ends are `Timestamp?`, unscaled keys on an untimed track: `groupStart = g` is `Range(start = Timestamp.unscaled(g), end = null)`, and the exclusive `groupEnd = e` is the inclusive `end = Timestamp.unscaled(e - 1u)`. A count of groups back has no replacement. `priority` moves onto each `Range`, as a `Byte` (see "Priorities are signed").
  > A subscription reads only the groups its own ranges cover. `TrackConsumer.update` throws on a time an untimed track can't serve.
- "Announcement captures are required ([#7484](https://github.com/moq-dev/moq/pull/7484))": drop; [#9800](https://github.com/moq-dev/moq/pull/9800) removed captures.
- "Decoder outputs take a `Delay` ([#7311](https://github.com/moq-dev/moq/pull/7311))": 0.5.3's field was `maxAgeUs`. Replace the first two lines with: "`AudioDecoderOutput.maxAgeUs` is `dev.moq.audio.DecoderOutput.delay: Delay?` plus `estimate: Boolean = true`, and `VideoDecoderOutput.maxAgeUs` is `dev.moq.video.DecoderOutput.delay: Delay?`; a null `delay` is zero for both." Keep the rest.
- "Compression moves to the track": `dev.moq.flate`, `WindowConfig.compression`, and the `SnapshotConfig` / `StreamConfig` names never shipped. Replace with: "`JsonSnapshotConfig.compression` and `JsonStreamConfig` are removed, as are the binary producers. Publish the track with `TrackInfo(compression = Compression.deflate(), ...)` instead; a consumer reads a compressed track with no option of its own."
- "Request handlers are `requests()` ([#6752](https://github.com/moq-dev/moq/pull/6752))": replace with: "`dynamic()` on `BroadcastProducer`, `TrackProducer`, and `TrackRequest` is `requests()`, returning `BroadcastRequests` and `TrackRequests` (were `BroadcastDynamic` and `TrackDynamic`); the `requestedTracks()` flow moves with them. `requestedTrack()` returns null at the end instead of throwing. `TrackRequest.abort(code)` is `reject(code)`. `OriginProducer.dynamic` is `claim` (see "Publishing goes through one `Route`"), and a track's handler serves fills (see "Track requests hand out fills")."
- "`Allocator` ([#6751](https://github.com/moq-dev/moq/pull/6751))": replace "`bandwidth()` is `allocator()`" with "`Moq.bandwidth()` and `Session.bandwidth()` are `allocator()`", and append [#5845](https://github.com/moq-dev/moq/pull/5845): "`reserve(demand, maxBps)` takes the track's `demand()` instead of the producer, and no longer throws."
- "Decoders read gaps and ends": replace with: "`AudioConsumer.frames()`, `VideoConsumer.frames()`, and `MediaConsumer.frames()` are `reads()` on `dev.moq.audio.Consumer`, `dev.moq.video.Consumer`, and `dev.moq.media.TrackConsumer`, and their `next()` returns a `Read` instead of a frame. Take `(read as? ReadFrame)?.frame` where you used the frame (a `dev.moq.video.DecodedFrame` for video); `ReadGap` marks lost media and `ReadEnd` where the publisher stopped its encoder, and what follows either does not continue what came before."
- "Durations are `java.time.Duration`": names `grant.expires`, `fill.maxDelay()`, and `consumer.delay()`, which 0.5.3 did not have. Replace the first line with: "`Durations.kt` is gone: the records carry `java.time.Duration` fields instead of `*Us` integers, so `backoff.initial`, `backoff.max`, `backoff.timeout`, `stats.rtt`, `info.maxAge`, and `output.frameDuration` read the field directly and return a `java.time.Duration` instead of a `kotlin.time.Duration`, and constructors take `initial =` instead of `initialUs =`. `Subscription.maxAge` and the decoder outputs' `maxAge` became `Delay`s (see those entries). The `timestamp` extensions became `Timestamp` fields (see "Timestamps are exact")." Keep the rest.
- "Connection state": overturned by [#9979](https://github.com/moq-dev/moq/pull/9979) and [#8478](https://github.com/moq-dev/moq/pull/8478). Replace with:
  > `Session.status()` (`ConnectionStatus`) and `Moq.epoch()` are `session.state()`, a `ConnectionState(revision, connects, phase)`, and `session.stateChanged(after)`, which suspends until a revision past `after`. `ConnectionPhase` is `ConnectionPhaseConnecting`, `ConnectionPhaseConnected(version)`, `ConnectionPhaseDisconnected`, `ConnectionPhaseMigrating(version)`, or `ConnectionPhaseClosed`, each carrying the last `failure`. `connects` is the old `epoch()`.
  > `Moq.connect` still returns once the first session is established, but the first dial is no longer retried: it throws the dial's error, or a relay's refusal of the credential, so retry `connect` yourself if the relay may not be up yet. An established session reconnects with `Backoff` as before.
- "Exact encoder rates and publication options": replace "construct producers with `(catalog, ProducerOptions(input, output, track, bandwidth))` under the matching audio/video namespace" with "construct `dev.moq.audio.Producer(catalog, ProducerOptions(input, output, track, bandwidth))` and call the suspending `dev.moq.video.Producer.open(catalog, ProducerOptions(input, output, track, bandwidth, lower))`".
- "`announce` takes an `AnnounceRoute`": drop. `AnnounceRoute` never shipped; "Publishing goes through one `Route`" covers `announce(route)`.
- "Media track names belong to the target": append: "`publishAudio(init)` / `publishVideo(init)` with `init.track` are `dev.moq.media.TrackProducer.audio(broadcast, Named(name), init)` / `.video(...)`."
- "JSON snapshot `deltaRatio` is `deltas`": replace "`SnapshotConfig.deltaRatio: UInt`" with "`JsonSnapshotConfig.deltaRatio: UInt` (now `dev.moq.json.SnapshotConfig`)", and "with a `refresh` ratio" with "with `TrackInfo(refresh = TrackRefresh(ratio = 8u), ...)`, which matches the old default".
- "Priorities are signed (#6142)": replace "`Subscription.priority`" with "the subscription priority (now `Range.priority`)".
- "`request` and `follow` name the two resolutions": replace "an optional `instance` to refuse every other publisher instance" with "an optional `identity: Identity?` to refuse every other stream", and "publisher instance" / "instance" with "stream" in the last sentence.
- "`ContainerFormat.FMP4` unwraps to Legacy (#6250)": `CMAF` was removed again ([#6449](https://github.com/moq-dev/moq/pull/6449)). Replace with: "A container import with `ContainerFormat.fmp4()` now publishes one Legacy frame per sample instead of one CMAF frame per fragment. The Kotlin package has no CMAF passthrough; republish CMAF with `moq import fmp4 --cmaf`."
- "Catalog references carry their instance": [#9807](https://github.com/moq-dev/moq/pull/9807) removed the catalog identity. Replace with: "`BroadcastConsumer.resolve(reference)` is `resolve(rendition)`, taking the catalog `Rendition` and reading its `broadcast` from it."
- "Timestamps stop at 2^61 - 1 microseconds (#6168)": replace the first line with: "A `Timestamp` whose `value` passes `2^61 - 1` throws `MoqException.TimeOverflow`, the most moq-lite-05/06 can carry."
- "A claim answers by publishing (#5678)": drop; covered by "Publishing goes through one `Route`".
- "Anchors can name a time (#6074)": drop; `Anchor` is gone ([#9265](https://github.com/moq-dev/moq/pull/9265)).
- "Rebuild the matching raw bindings": drop; `dev.moq:moq` pins its `moq-ffi`.
- "JSON consumers emit timestamps (#5677)": replace "`timestamp` as a `Duration?`" with "`timestamp` as a `Timestamp`", "`Timed<T>(value, timestamp)`" with "`Timed<T>(value, timestamp: Timestamp)`", and drop "Timestamps are rounded down to a whole microsecond."
- "Ranges filter reads (#5929)": drop, folded into "Subscriptions take a delay and ranges".
- "Track demand reports the wanted group (#5930)": `wanted()` is a `Boolean` since [#9054](https://github.com/moq-dev/moq/pull/9054). Replace with: "`TrackDemand.isUsed()`, `used()`, and `unused()` are gone, as are `name()`, `used()`, and `unused()` on `TrackProducer`. `wanted()` returns whether anyone subscribes, and `wantedChanged()` suspends until it changes (the first call returns at once): loop until it returns true where you called `used()`, and false where you called `unused()`. `TrackInfo(refresh = n)` is `TrackInfo(refresh = TrackRefresh(ratio = n), ...)`, and `demand.refresh()` waits for a subscriber asking for a new group."
- "`CongestionControl` gained `NONE` (#5926)": drop. 0.5.3 had no congestion setting; `QuicConfig(congestionControl = CongestionControl.bbr())` (or `cubic()`, `unlimited()`) is new.
- "Subscriptions carry group ranges (#5732)": drop, folded into "Subscriptions take a delay and ranges".
- "`Following.available()` waits for the next publisher instance (#5700)": drop, folded into "`Following.available()` returns null once the path goes offline".
- "A timed track refuses a group that rewinds (#5803)": replace "Writing a frame fails" with "`writeFrame`, `appendGroup`, and `createGroup` throw", "a lower-sequence group's" with "a lower group's", and add "or when a frame is stamped below the frame before it in its group".
- "Bandwidth reserves a track's demand (#5845)": drop, folded into "`Allocator`".
- "Media subscribe and fetch take a catalog rendition (#5834)": 0.5.3 had no `TrackConfig`. Replace the text with: "`BroadcastConsumer.subscribeMedia(name, container, subscription)` and `fetchMediaGroup(name, sequence, container, options)` are `dev.moq.media.TrackConsumer.subscribe(broadcast, TrackConfig(rendition, subscription))` and `GroupConsumer.fetch(broadcast, GroupConfig(rendition, start, options))`, taking a `VideoRendition(id, video)` or `AudioRendition(id, audio)` instead of a track name and container, and following its broadcast and track." Keep the code.
- "Native codecs have `audio` and `video` packages (#5694)": fields and constructors changed again ([#8121](https://github.com/moq-dev/moq/pull/8121), [#9920](https://github.com/moq-dev/moq/pull/9920), [#9923](https://github.com/moq-dev/moq/pull/9923)). Replace with:
  > ### Native codecs have `audio` and `video` packages (#5694)
  >
  > `BroadcastProducer.encodeAudio` is `dev.moq.audio.Producer(catalog, ProducerOptions(input, output, track, bandwidth))`, and `encodeVideo` is the suspending `dev.moq.video.Producer.open(catalog, ProducerOptions(input, output, track, bandwidth, lower))`, where `catalog` is `dev.moq.media.CatalogProducer(broadcast)`. The video producer's `write`, `cut`, `setBitrate`, and `finish` suspend: finish each before the next (a call made while one is in flight throws `MoqException.Busy`).
  > `BroadcastConsumer.decodeAudio` / `decodeVideo` are `dev.moq.audio.Consumer.subscribe(broadcast, id, rendition, output)` / `dev.moq.video.Consumer.subscribe(broadcast, id, rendition, output)`.
  > The producers' `name()`, `used()`, and `unused()` are gone: read subscriber state through `demand()`. `resetEpoch()` is `reanchor()`.
  > `VideoEncoderOutput.gop: UInt?` (frames) is `join: java.time.Duration?`, the group duration: `gop = 60u` at 30 fps is `join = Duration.ofSeconds(2)`. `kind: VideoEncoderKind` is `backend: dev.moq.video.EncoderBackend`, and `autoEncoder`, `hardwareEncoder`, `softwareEncoder`, and `namedEncoder` move to `dev.moq.video`.
  > `dev.moq.audio.Encoder` and the suspending `dev.moq.video.Encoder.open` encode without publishing.
  >
  > ```kotlin
  > val catalog = dev.moq.media.CatalogProducer(broadcast)
  > val video = dev.moq.video.Producer.open(catalog, dev.moq.video.ProducerOptions(input = input, output = output))
  > val reads = dev.moq.video.Consumer.subscribe(consumer, id, rendition, decoder).reads()
  > ```
- "Announcements are events with a restart": drop, folded into "Announcements are a listing".
- ""Epoch" means only the publisher epoch (#5146)": replace with: "`Moq.epoch()` is `moq.session.state().connects`, and `AudioProducer.resetEpoch()` is `dev.moq.audio.Producer.reanchor()`."
- "`connect` takes a `ClientConfig`": add servers ([#9920](https://github.com/moq-dev/moq/pull/9920)), zero refusals ([#9970](https://github.com/moq-dev/moq/pull/9970)), and backoff ([#8954](https://github.com/moq-dev/moq/pull/8954)). Replace the text with:

  > `Moq.connect(url, tlsVerify, tlsRoots, ..., subscribe)` is `Moq.connect(url, ClientConfig(...))`: `tlsVerify = false` is `tls = ClientTls(insecure = true)`; `tlsRoots`, `tlsSystemRoots`, `tlsFingerprints`, `tlsCert`, and `tlsKey` are `ClientTls` fields; `maxStreams` is `quic = QuicConfig(maxStreams = ...)`; `websocketEnabled` and `websocketDelay` are `websocket = WebSocketConfig(enabled, delay)`; `reconnect = false` is `once = true`; `subscribe` is `consume`. A value the native side cannot use throws `MoqException.Config`, including a bad bind address. A zero `timeout`, `QuicConfig.idleTimeout`, `pingInterval`, or `maxStreams` is refused: use `timeoutUnlimited`, `idleTimeoutUnlimited`, or null.
  >
  > `Backoff(initialUs, multiplier, maxUs, timeoutUs)` is `Backoff(initial, multiplier, max, maxUnlimited, timeout)`, all optional `java.time.Duration`s where null takes the default. `max = Duration.ZERO` retries at once and `maxUnlimited = true` uncaps the delay. `timeout = Duration.ZERO` gives up at the first failure, and the default (null) now retries forever where 0.5.3 gave up after 10 s: pass `Duration.ofSeconds(10)` to keep that.
  >
  > `Server.listen(bind, tlsCert, tlsKey, tlsGenerate, publish, subscribe)` is `Server.listen(ServerConfig(bind, tls = ServerTls(cert, key, generate), publish = ..., consume = ...))`. With neither origin set, each session gets its own origin instead of sharing one, and `Server.createBroadcast` is gone: create an `OriginProducer`, pass it as `publish` (and `consume` to share what sessions publish), and call `origin.route(...)`. A request takes its origins in `accept(publish, consume)`, where null inherits the server's origin. `reject(401)` and `reject(403)` no longer mean unauthorized: call `rejectUnauthorized()`; `reject(code)` takes an application code. `Moq.close()` and `Server.close()` release the native handles.

  Keep the code block.
- "Data tracks wrap a track": replace the second line with: "Create the track, then wrap it: `dev.moq.json.SnapshotProducer(broadcast, track, SnapshotConfig(deltas))`, `StreamProducer(broadcast, track)`, `SnapshotConsumer(broadcast, name, config)`, and `StreamConsumer(track)`. Opaque bytes, including what the binary producers wrote, go on the `TrackProducer` directly." In the code, `publishTrack("state", null)` must pass a `TrackInfo` naming `maxAge` or stay null.
- "Media lives in `dev.moq.media`": replace `AudioFormat.OPUS` in the code with `AudioFormat.opus()`, and append: "`BroadcastConsumer.catalog()` is `dev.moq.media.catalog(broadcast)`, and `subscribeCatalog()` is `CatalogConsumer.subscribe(broadcast, delay)`. `MediaProducer.flush(timestampUs)` and `seek(sequence)` are gone: write the next frame at its timestamp. `Catalog` gains `timestamp`. The root `MediaProducer`, `MediaStreamProducer`, `ContainerProducer`, `ContainerStreamProducer`, `MediaConsumer`, `MediaGroupConsumer`, `CatalogConsumer`, `Catalog`, `MediaFrame`, `Video`, `Audio`, `VideoHint`, `AudioFormat`, `VideoFormat`, `ContainerFormat`, `VideoProperties`, `AudioInit`, `VideoInit`, `ContainerInit`, and `Dimensions` typealiases are `dev.moq.media.TrackProducer`, `TrackStreamProducer`, `ContainerProducer` (both), `TrackConsumer`, `GroupConsumer`, and the same names for the rest."
- "Container byte streams use `ContainerProducer` (#5919)": replace `ContainerFormat.FMP4` in the code with `ContainerFormat.fmp4()`.
- "Timestamps are optional": overturned by [#6946](https://github.com/moq-dev/moq/pull/6946) and [#8638](https://github.com/moq-dev/moq/pull/8638). Replace with:
  > ### Timestamps are exact
  >
  > Every `timestampUs: ULong` is a `Timestamp(value, scale)`, and the `timestamp` extension properties are gone: `Frame`, `Datagram`, `MediaFrame`, `dev.moq.audio.Frame`, `dev.moq.video.Frame`, and `dev.moq.video.DecodedFrame.timestamp()`. Build one with `duration.toTimestamp()` or `Timestamp(t, 1_000_000uL)` for `timestampUs = t`, and read it with `toDuration()`. `scale` is null on an untimed track, where `value` is the group key: write `Timestamp.unscaled(key)` there.
  > A raw track you publish is untimed by default: pass `TrackInfo(timescale = 1_000_000uL, ...)` to keep 0.5.3's microsecond default. `CatalogProducer.now()` samples the broadcast clock for local-event stamps.
- "Subscriber staleness is `maxDelay`": drop, folded into "Subscriptions take a delay and ranges" and "Decoder outputs take a `Delay`".
- "`Transport` gains `WEB_TRANSPORT`": replace the first line with: "`Transport` loses `IROH` and gains `WEB_TRANSPORT`, `UNKNOWN`, and `TLS`, so an exhaustive `when` needs the new branches: a WebTransport session reports `WEB_TRANSPORT`, so `QUIC` now means raw QUIC only, and a `tls://` stream reports `TLS`, not `TCP`."
- "Routes have one cost (#4661)": drop, folded into "Publishing goes through one `Route`".
- "Decoded video frames are objects": replace with: "`VideoDecodedFrame` is `dev.moq.video.DecodedFrame`, a closeable handle with `timestamp()` (a `Timestamp`), `width()`, `height()`, `pixels(format)`, and `surface()`. `VideoDecoderOutput.format` is gone; set `surface = true` to keep the decoder's native surface. Replace `frame.data` with `frame.use { it.pixels(dev.moq.video.PixelFormat.rgba()) }`."

### Missing notes

#### Published on maven.moq.dev ([#9905](https://github.com/moq-dev/moq/pull/9905))

`dev.moq:moq` 0.22 publishes only to `https://maven.moq.dev`; 0.5.3 and earlier stay on Maven Central. Add the repository, scoped to the group:

```kotlin
repositories {
    exclusiveContent {
        forRepository { maven("https://maven.moq.dev") }
        filter { includeGroup("dev.moq") }
    }
    mavenCentral()
}
```

#### Android requires API 26 ([#9908](https://github.com/moq-dev/moq/pull/9908))

The Android artifact requires Android 8.0 (API 26): raise the app's `minSdk` to 26, or stay on 0.5. The bindings no longer bundle `libc++_shared.so`; an app whose own native code links `c++_shared` packages it itself.

#### Groups are created from their first frame ([#9848](https://github.com/moq-dev/moq/pull/9848))

`TrackProducer.appendGroup()` and `createGroup(sequence)` are `appendGroup(frame)` and `createGroup(frame)`, taking the group's first `Frame(payload, timestamp)`. A group is keyed by its first frame's timestamp, which `GroupProducer.start()` and `GroupConsumer.start()` return (was `sequence()`); on an untimed track pass `Timestamp.unscaled(key)`, choosing a key past the newest group. The same rename applies to `MediaGroupConsumer`, `fetchGroup(name, start)`, and `TrackProducer.finishAt(finalStart)`. A start at or before a group the track holds throws `TimestampMismatch`.

#### Audio and video types live in their packages ([#5694](https://github.com/moq-dev/moq/pull/5694), [#9920](https://github.com/moq-dev/moq/pull/9920))

The root `AudioProducer`, `AudioConsumer`, `AudioFrame`, `AudioCodec`, `AudioSampleFormat`, `AudioEncoderInput`, `AudioEncoderOutput`, and `AudioDecoderOutput` typealiases are `dev.moq.audio.Producer`, `Consumer`, `Frame`, `Codec`, `SampleFormat`, `EncoderInput`, `EncoderOutput`, and `DecoderOutput`. The root `VideoProducer`, `VideoConsumer`, `VideoFrame`, `VideoCodec`, `VideoPixelFormat`, `VideoEncoderInput`, `VideoEncoderOutput`, `VideoEncoderKind`, `VideoDecoderOutput`, and `VideoDecodedFrame` are `dev.moq.video.Producer`, `Consumer`, `Frame`, `Codec`, `PixelFormat`, `EncoderInput`, `EncoderOutput`, `EncoderBackend`, `DecoderOutput`, and `DecodedFrame`. `JsonSnapshotProducer`, `JsonSnapshotConsumer`, `JsonStreamProducer`, `JsonStreamConsumer`, and `JsonSnapshotConfig` are `dev.moq.json.SnapshotProducer`, `SnapshotConsumer`, `StreamProducer`, `StreamConsumer`, and `SnapshotConfig`. `AnnouncedBroadcast`, `AnnounceUpdate`, `OriginDynamic`, `BroadcastDynamic`, `TrackDynamic`, `GroupRequest`, `Bandwidth`, and `ConnectionStatus` are `Following`, `AnnounceEvent`, `Claim`, `BroadcastRequests`, `TrackRequests`, `Fill`, `Allocator`, and `ConnectionState`.

#### Format selectors are objects ([#9359](https://github.com/moq-dev/moq/pull/9359), [#9129](https://github.com/moq-dev/moq/pull/9129))

`AudioFormat`, `VideoFormat`, `ContainerFormat`, `dev.moq.video.Codec`, and `dev.moq.video.PixelFormat` are objects built from companion functions and compared with `==` or `name()`: `AudioFormat.OPUS` is `AudioFormat.opus()`, `VideoPixelFormat.RGBA` is `dev.moq.video.PixelFormat.rgba()`, `VideoCodec.H264` is `dev.moq.video.Codec.h264()`. The Annex B video formats are `VideoFormat.h264()` and `h265()` (were `AVC3` and `HEV1`). `Container` gains `Raw`, `Cts`, and `Unknown`: add the branches to an exhaustive `when`, and skip an `Unknown` rendition.

#### Errors ([#9920](https://github.com/moq-dev/moq/pull/9920), [#9970](https://github.com/moq-dev/moq/pull/9970))

`MoqException` loses `Reject`, `InvalidRoute`, and `InvalidPattern`, and gains `Dropped`, `Expired`, `InvalidPrefix`, `InvalidIdentity`, `Config`, `UnsupportedCatalog`, `UnsupportedConfig`, and `OutOfRange`; `ProtocolKind` loses `KEY_VALUE_FORMATTING` and `SESSION_CLOSED` and gains `TOO_MANY_REQUESTS`, `EXPIRED`, `MALFORMED_AUTH_TOKEN`, `UNSUPPORTED`, `CONTROL_TIMEOUT`, `GROUP_TOO_LARGE`, and `SKIP`, so an exhaustive `when` needs updating. A reader of a producer released unfinished gets `Dropped` where 0.5.3 gave `Internal`, and a track or group whose session closed throws `Closed` instead of `Protocol` with `SESSION_CLOSED` (`isShutdown` covers it). New: `MoqException.retry` returns a `Retry` (`SAME`, `REROUTE`, `NEVER`) saying whether to retry a failed call.

#### Flows follow their handles

`TrackConsumer.datagrams()` is `DatagramConsumer.datagrams()`, `BroadcastDynamic.requestedTracks()` is `BroadcastRequests.requestedTracks()`, `TrackDynamic.requestedGroups()` is `TrackRequests.requestedFills()`, `OriginDynamic.requestedBroadcasts()` is `Claim.requestedBroadcasts()`, `Moq.announcements()` / `OriginConsumer.announcements()` are `announced(config).updates()`, `BroadcastConsumer.catalog()` is `dev.moq.media.catalog(broadcast)`, and `JsonSnapshotConsumer.values()` / `JsonStreamConsumer.values()` emit `json.Value` instead of `String` (see "JSON consumers emit timestamps"). Each flow cancels its handle when collection ends.

#### Tracks received over moq-lite-05/06 are untimed ([#9954](https://github.com/moq-dev/moq/pull/9954))

Not in this package's input list, but #9954's Impact covers every SDK on `moq-ffi`. A raw or datagram track received over moq-lite-05/06 arrives untimed: `TrackConsumer.info().timescale` is null, and each `Frame` and `Datagram` carries `Timestamp.unscaled(key)` (its group key, or a datagram's sequence) instead of the publisher's timestamp. Sessions negotiate moq-lite-06 by default, so this covers default connections. Media in the Legacy, LOC, or CMAF containers carries its own time and is unaffected.

### Auto-trait changes

- None; api-diff does not cover the Kotlin wrapper.

### Disposition

- Covered by `## Unreleased` (after the corrections above): #9979, #9965, #9923, #9920, #9800, #9720, #9719, #9265, #9190, #9151, #9054, #9038, #8954, #8948, #8944, #8907, #8850, #8478, #8375, #8370, #8292, #8121, #8088, #8063, #8017, #7864, #7847, #7806, #7736, #7729, #7697, #7691, #7678, #7597, #7489, #7403, #7311, #7193, #7077, #7046, #7044, #6946, #6923, #6752, #6751, #6745, #6720, #6660, #6648, #6487, #6473, #6436, #6432, #6410, #6250, #6244, #6171, #6168, #6142, #6054, #5930, #5926, #5919, #5907, #5834, #5732, #5694, #5678, #5677, #5560, #5261, #5146, #4917, #4915, #4822, #4661, #4519, #4384, #4266, #4152, #4094, no-number "name the decoded frame's view surface" (folded into "Decoded video frames are objects")
- Covered by the Missing notes above: #9908, #9905, #9848, #9359, #9002, #8915, #8638, #7090
- Covered by its Impact (behavior; the cut copies its Kotlin line): #9847 (reads past a failed group), #9550 (dropping an unwatched producer ends its track cleanly; its `abort_unwanted` removal nets out the two PRs that added it, listed below), #9529 (held groups arrive in Group Order)
- No note needed: #9251 (grants are prefixes; signatures unchanged), #9196 (docs), #9029 (sockets never shipped; see the "Socket sessions" correction), #8906 (`abort_unwanted` added and removed on `main`), #8897 (`abort_unwanted` added and removed on `main`), #8853 (qlog support check added and removed on `main`), #8838 (`RouteInfo.rtt` added and removed on `main`), #8772 (sockets), #8516 (credential handles are new), #8458 (`RouteInfo.rtt` added and removed on `main`), #8366 (`instance` never shipped; it is `identity`), #8303 (wrapper internals), #8266 (Rust names), #8204 (`main`-only anchor), #8115 (sockets), #7883 (sockets; IETF starts), #7753 (tests), #7699 (`lower` is new), #7484 (captures added and removed on `main`), #7029 (additive rate control), #6994 (takeover behavior, in the listing entry), #6834 (token handles are new), #6744 (Rust/JS exports), #6624 (guide fixes), #6597 (additive JSON window), #6519 (ranges refuse what the wire drops, behavior), #6517 (media crates), #6465 (ranges start at a frame 0, behavior), #6177 (tokens are new), #6091 (docs; the "Rebuild the matching raw bindings" entry is dropped), #6052 (C package), #5559 (additive timebase), #5356 (additive media group decode), #4916 (`main`-only Live marker), #8984 (its "`Delay.min` is also the hole wait" is superseded: since #9265 the max is how long a missing group is waited for)

## Open decisions

Listed under `## Waiting` in [the delta pass](/quest/m3/release/migrate-audit.md) until answered.

1. The BRIEF says to skip #9919, #9920, #9923, #9924, #9930, and #9970 as unmerged, but all six are merged on HEAD, and #9920, #9923, and #9970 reshape the final API of every package here (servers, video producers, error variants, zero refusals).
   - Recommended: keep them in this audit, as the corrections above do, so the guides describe what 0.22 ships.
   - Leave them to the later delta pass, and strip their effects from the corrections above.
2. The bindings lost CMAF passthrough: [#6250](https://github.com/moq-dev/moq/pull/6250) made fMP4 import unwrap to Legacy and added `MoqContainerFormat::Cmaf` to keep CMAF, then [#6449](https://github.com/moq-dev/moq/pull/6449) removed it again. A 0.4.28 or 0.5 binding user who republished CMAF fragments now has no way to do so from moq-ffi, Python, or Kotlin.
   - Recommended: accept it and document it, as the corrections do (point at the Rust importer and the `moq` CLI); add a passthrough selector later only if a binding user asks.
   - Restore a CMAF passthrough selector in moq-ffi before the cut.
3. The Python and Kotlin `## Unreleased` sections need about 60 rewrites each, and most entries describe `main`-only steps. Should the cut apply them entry by entry, or rewrite each wrapper guide from the 0.5 source?
   - Recommended: rewrite each wrapper's 0.22 section from the corrected entries above, ordered by area (connect, publish, subscribe, media, JSON, errors), and drop the `main` history. That is cheaper to check than 60 patches.
   - Apply the corrections in place, keeping the current order.

## Notes for the cut

- Every guide's `## Unreleased` here is a `main` changelog. Roughly a third of its entries describe API that no release had (sockets, `AnnounceRoute`, `Publication`, `prepare`, `Anchor`, `instance`, `max_age_unlimited`, `CongestionControl.NONE`, `ContainerFormat.CMAF`, `moq.flate`, `max_delay`). The corrections drop or rewrite each one against `origin/release`.
- `abort_unwanted` is net zero: [#8897](https://github.com/moq-dev/moq/pull/8897) and [#8906](https://github.com/moq-dev/moq/pull/8906) added it, and [#9550](https://github.com/moq-dev/moq/pull/9550) removed it before any release. Only a foreign implementation built against `main` between them would notice, so no note.
- `created` ([#9967](https://github.com/moq-dev/moq/pull/9967), [#10034](https://github.com/moq-dev/moq/pull/10034)): the bindings expose no created or arrival stamp, and the FFI writes already took a frame, so no binding note.
- `Dropped` vs `Unroutable` ([#8881](https://github.com/moq-dev/moq/pull/8881)): net from release, a reader of a producer released unfinished gets `Dropped` where it got `Internal`; that is in each "Errors" note. `Unroutable` keeps its meaning (no covering route).
- `Delay` / `maxDelay` ([#7403](https://github.com/moq-dev/moq/pull/7403)): net shape is `Subscription { delay: Delay { min, max }, ranges }`. Python's bare `Subscription()` keeps a zero max; Kotlin's `Subscription` and `Delay` have no defaults, so callers name `delay` (or start from `Subscription.default()`) and `TrackInfo` callers name `maxAge`.
- `kt/gradle.properties` on HEAD says `moq.version=0.5.1`, below the published 0.5.3, and `py/moq-rs/pyproject.toml` says 0.6.0; the cut sets both to 0.22.
- [#9905](https://github.com/moq-dev/moq/pull/9905) moves Kotlin publishing to maven.moq.dev only; `kt/README.md` already documents it, but neither Kotlin `MIGRATE.md` does, hence the two missing notes.
- [#9954](https://github.com/moq-dev/moq/pull/9954) is in only the `rs/moq-ffi` input list, but its Impact names `py/moq-rs` and every SDK on `moq-ffi`, so the Python and Kotlin sections carry the note too.
- The FFI "Errors" note was checked against both `MoqProtocolKind` enums: the seven kinds [#8955](https://github.com/moq-dev/moq/pull/8955) lists as removed were added and removed on `main` except `KeyValueFormatting`.
- api-diff's `moq-ffi (UniFFI)` section diffs the generated C++ header, which has no auto traits; it does not cover the Python or Kotlin wrappers, which were compared by reading the source.
