# Migrating the Go moq.dev/moq module

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### Finished media follows catalog history

A finished media track with a known end now stays available to late subscribers only while the catalog retains it.
The catalog keeps at most 64 finished tracks and checks their max age as media advances or tracks change.
Eviction ends demand, removes the catalog entry and frees the name. Existing readers can drain their data.
A lookup by name can still read cached groups or reach a live track request handler.
Use a new name for new content even after eviction.

Finished raw tracks, JSON windows and media without a known end still stay until broadcast close.
JSON snapshots and streams finished without an end still leave at finish.
This supersedes the [earlier lifetime guarantee for finished media](https://github.com/moq-dev/moq/pull/6157).

### Track consumers split by read order

`TrackConsumer` now exposes arrival-order `RecvGroup` and `Groups`. Use `BroadcastConsumer.SubscribeTrackOrdered` or `TrackProducer.ConsumeOrdered` for an `OrderedTrackConsumer` with `NextGroup`, `ReadFrame`, and `Groups`.

The Go wrapper keeps `ClientTLS`, `ServerTLS`, and `WebSocketConfig` for source compatibility. It now rejects contradictory trust settings, unpaired client certificate/key fields, mismatched server certificate/key lists, generated TLS combined with file identities, and a disabled WebSocket fallback with a delay. These return `ErrConfig`.

### Server binds in `Listen`

`Listen` now calls the async native constructor. `LocalAddr` and `CertFingerprints` are available
immediately, and `CertFingerprints` no longer returns an error.

### `video.NamedBackend("openh264")` no longer decodes ([#14783](https://github.com/moq-dev/moq/pull/14783))

Decode with `video.SoftwareBackend()` or `video.NamedBackend("kodecs-h264")` instead. `"openh264"` still names the software encoder.

### Settled dials and local mistakes match no sentinel ([#14799](https://github.com/moq-dev/moq/pull/14799))

These errors changed kind, and the new kinds have no `Err*` sentinel. `moq.RetryOf(err)` returns `RetryNever` for each.

- A dial that can never work, such as a URL no transport dials or a 404, no longer matches `ErrConnect`. `ErrConnect` now means a later dial may work.
- A track name the broadcast already holds no longer matches `ErrInternal`, `ErrMedia`, or `ErrCodec`.
- A timestamp that does not fit its track no longer matches `ErrProtocol`, and `ProtocolErrorOf` returns nil for it. Nor does a media write that goes back before the previous group match `ErrCodec` or `ErrMux`, or an unscaled encoded frame `ErrCodec`.

```go
// Before
if errors.Is(err, moq.ErrConnect) {
    return redial()
}
// After
if retry, ok := moq.RetryOf(err); ok && retry == moq.RetrySame && !moq.IsAuth(err) {
    return redial()
}
```

### `Session.Closed(ctx)` no longer closes the session

When `ctx` ends, `Closed` returns `ctx.Err()` and leaves the session connected. It used to disconnect with `Cancel(0)`. Existing code still compiles, so check each caller that cancelled `ctx` to disconnect: without an explicit `Cancel` or `Shutdown`, the session stays connected until it is garbage collected.

```go
go func() {
    defer session.Cancel(0) // or Shutdown() to drain first
    _ = session.Closed(ctx)
}()
```

`Server.Serve(ctx)` still closes its sessions when `ctx` ends.

## 0.7 -> 0.22

### `Dial` takes a `ClientConfig`

`Dial(ctx, url, opts ...ClientOption)` is `Dial(ctx, url, moq.ClientConfig{...})`. Every `With*` client option and `ClientOption` are gone; the zero `ClientConfig` dials with the native defaults, and a value the native side cannot use fails `Dial` with `ErrConfig`, a bad bind address included.

| 0.7 | 0.22 |
| --- | --- |
| `WithTLSVerify(false)` | `TLS: moq.ClientTLS{Insecure: true}` |
| `WithTLSRoots(p...)`, `WithTLSSystemRoots(b)`, `WithTLSFingerprints(f...)` | `ClientTLS{Roots, SystemRoots: &b, Fingerprints}` |
| `WithClientTLSCert(p)`, `WithClientTLSKey(p)` | `ClientTLS{Cert, Key}` |
| `WithBind(addr)` | `Bind: addr` |
| `WithQUICMaxStreams(n)` | `QUIC: moq.QUICConfig{MaxStreams: n}` |
| `WithWebSocketEnabled(b)`, `WithWebSocketDelay(d)` | `WebSocket: moq.WebSocketConfig{Enabled: &b, Delay: &d}` |
| `WithPublishOrigin(o)`, `WithSubscribeOrigin(o)` | `Publish: o`, `Consume: o` |
| `WithReconnect(false)` | `Once: true` |
| `WithBackoff(b)` | `Backoff: b` |

`Backoff.Initial`, `Max`, and `Timeout` are `*time.Duration`. Nil keeps the default, and zero now means zero: an `Initial` or `Max` of 0 retries at once, and a `Timeout` of 0 gives up at the first failure. `RetryForever` is gone: leave `Timeout` nil, since the default no longer gives up (0.7 gave up after 10s; set `Timeout` to keep a bound). `MaxUnlimited` lifts the cap on the delay.

`SSLKEYLOGFILE` alone no longer writes TLS session secrets: set `QUICConfig.Keylog` as well, and without `SSLKEYLOGFILE` the dial or listen fails. A zero `Timeout`, `QUIC.IdleTimeout`, or `QUIC.PingInterval` is refused: set `TimeoutUnlimited`, `QUICConfig.IdleTimeoutUnlimited`, or leave `PingInterval` nil.

```go
client, err := moq.Dial(ctx, url, moq.ClientConfig{TLS: moq.ClientTLS{Insecure: true}, Once: true})
```

### `Listen` takes a `ServerConfig`

`Listen(ctx, bind, opts ...ServerOption)` is `Listen(ctx, moq.ServerConfig{...})`, mirroring `ClientConfig`; `ServerOption` and every server `With*` option are gone. An empty `Bind` binds `[::]:443`.

| 0.7 | 0.22 |
| --- | --- |
| `Listen(ctx, bind, ...)` | `Bind: bind` |
| `WithTLSCert(p...)`, `WithTLSKey(p...)`, `WithTLSGenerate(h...)` | `TLS: moq.ServerTLS{Cert, Key, Generate}` |
| `WithServerPublishOrigin(o)`, `WithServerSubscribeOrigin(o)` | `Publish: o`, `Consume: o` |

```go
server, err := moq.Listen(ctx, moq.ServerConfig{Bind: "[::]:4443", TLS: moq.ServerTLS{Generate: []string{"localhost"}}})
```

- With neither `Publish` nor `Consume`, each session gets its own origins instead of sharing one: pass the same origin as both to share.
- moq-lite-07 is now the default version, and on it an origin forwards only the broadcasts published on it. An origin that relays between sessions, such as one passed as both `Publish` and `Consume`, must be created with `moq.NewOriginProducerWithConfig(moq.OriginConfig{Proxy: true})`.
- `Server.CreateBroadcast` and `ErrNoPublishOrigin` are gone: route on the origin you passed, `o.Route(path, moq.RouteOptions{})`.
- `Server.Requests(ctx)` is `All(ctx)`.
- `Request.SetPublish` / `SetConsume` are arguments: `Accept(ctx, publish, consume)`, where nil inherits the server's origin.
- `Request.Reject(ctx, code)` takes an application code only; 401 and 403 no longer mean unauthorized. Call `RejectUnauthorized(ctx)`.
- QUIC tuning and keylog go through `ServerConfig.QUIC`, and `Versions` restricts the accepted versions.

### `Dial` fails fast, and sessions report a state

`Dial` still returns once the session is established, but the first dial is never retried: it returns that dial's error, or the relay's refusal of the credential (`IsAuth`), so a client started before its relay is reachable calls `Dial` again. A session counts as established once the peer accepts its credential (on moq-lite 03/04, which never answer, once it stays up 1s). `Backoff` paces only redials of an established session.

- `Session.Status(ctx)` and the `StatusConnected` / `StatusDisconnected` / `StatusMigrating` constants are `State()` and `StateChanged(ctx, state.Revision)`, returning a `ConnectionState` (`Revision`, `Connects`, `Phase`). Type-switch on `Phase`: `ConnectionPhaseConnecting{Failure}`, `ConnectionPhaseConnected{Version}`, `ConnectionPhaseDisconnected{Failure}`, `ConnectionPhaseMigrating{Version, Failure}`, `ConnectionPhaseClosed{Failure}`, and `ConnectionPhaseUnknown` for a phase this version cannot name yet. Cancelling a state wait cancels only that wait.
- `Session.Epoch()` is `State().Connects`.
- `Session.Shutdown()` now requests a draining close instead of cancelling. `Session.Drain(ctx)` is gone: call `Shutdown()`, then `Closed(ctx)` to wait for the drain and receive delivery failures. `Cancel(0)` closes at once, as `Shutdown()` did. `Client.Close()` waits for the drain and returns its error.
- `Session.Bandwidth()` is `Allocator()` (see `Allocator` below).
- `Session.Stats()` returns the wrapper's `ConnectionStats`: `RttUs` is `RTT *time.Duration`, and `EstimatedRecvRateBps` is gone. Hold the `*BandwidthConsumer` that `Session.RecvBandwidth()` returns (nil when the version has no PROBE), read `Rate()` or wait with `RateChanged(ctx)`, and `Cancel()` it to stop probing.

### Errors

- `IsAuthError` is `IsAuth`, which also matches an expired or malformed token, an `Unauthorized` or `Expired` session close, and a track revocation.
- `ProtocolError(err) (ffi.MoqProtocolError, bool)` is `ProtocolErrorOf(err) (moq.ProtocolError, bool)`; the struct keeps `Scope`, `Code`, `Kind`, and `Message`.
- Errors that carried a positional string (`Transport`, `Internal`, `Connect`, ...) name it `Reason`: read `Reason` instead of `Field0`.
- `ErrReject` (nothing produced it), `ErrInvalidRoute`, and `ErrNoPublishOrigin` are gone; `ErrInvalidPattern` is `ErrInvalidPrefix`. New: `ErrConfig`, `ErrDropped`, `ErrExpired`, `ErrInvalidIdentity`, `ErrOutOfRange`, `ErrUnsupportedCatalog`, and `ErrUnsupportedConfig`. Audio and video setup returns `ErrUnsupportedConfig` when no decoder accepts the rendition: try another one there. Audio and video errors wrapping a transport, container, or timestamp failure arrive as that failure (`ErrProtocol`, `ErrNotFound`, `ErrClosed`, `ErrTimeOverflow`, ...) instead of `ErrAudio` / `ErrVideo`.
- `ProtocolKindKeyValueFormatting` is gone (compare `Code`), and `ProtocolKindSessionClosed` is gone: a track or group whose session closed returns `ErrClosed`. New kinds: `ProtocolKindControlTimeout`, `Expired`, `GroupTooLarge`, `MalformedAuthToken`, `Skip`, `TooManyRequests`, and `Unsupported`.
- `TransportIroh` is gone; new: `TransportWebTransport` (`TransportQUIC` now means raw QUIC only), `TransportTLS` (a TLS stream link reports it instead of `TransportTCP`), and `TransportUnknown`.
- A panic in a background task returns `ErrTask` with the panic message, and other objects keep running.
- A call on a track, broadcast, or datagram request after `Accept` or `Reject` returns `ErrAlreadyResponded`.
- `ErrCancelled` now means only that you cancelled that handle or its ctx yourself. A cancelled stream, whether its publisher, the peer, or this side cancelled it (a group `Abort()` included), is an `ErrProtocol` whose `ProtocolErrorOf` kind is `ProtocolKindCancel`, and a cleanly closed session, `Cancel(0)` included, returns `ErrClosed` from `Closed` and `Client.Close`. A NOT\_FOUND or UNAUTHORIZED code from the peer returns `ErrNotFound` or `ErrUnauthorized` instead of `ErrProtocol`. A stream a peer resets with NOT\_SUPPORTED is an `ErrUnsupported` instead of an `ErrProtocol`.

### Publishing goes through a `Route`

`OriginProducer.CreateBroadcast(path)` and `Client.CreateBroadcast(path)` are `Route(path, moq.RouteOptions{...})`, which returns a `*Route`; `Route.Broadcast()` is the producer. `BroadcastProducer.Announce(route)` and `Unannounce()` are `Route.Announce()` and `Withdraw()`, and re-pricing is `SetCost(cost)`. A route is announced at once unless `RouteOptions.Hidden`: set it, fill the catalog, then call `Announce()` to keep 0.7's create-then-announce order.

Keep the `*Route` reachable while the broadcast should stay announced: `Cancel()`, or the collector reclaiming it, retracts it, while `BroadcastProducer.Close()` ends both.

`moq.Route` (`Hops`, `Cost`, `Cold`) is split: what you announce is `RouteOptions{Hidden, Cost, Identity}`, where `Identity` points at a `moq.NewStableIdentity(id, epoch)` for a stable stream, and what announcements report is `RouteInfo{Cost, Identity, Available}`. The origin builds hop chains, and `Cold` is gone.

```go
route, err := origin.Route("live/cam", moq.RouteOptions{Hidden: true})
broadcast := route.Broadcast()
// publish tracks and the catalog, then:
err = route.Announce()
```

### Serving on demand

- `OriginProducer.Dynamic(prefix, route)` is `Claim(prefix, moq.RouteOptions{...})`, returning a `*Claim`. `OriginDynamic.RequestedBroadcast(ctx)` is `Claim.Requested(ctx)` and `Requests(ctx)` is `All(ctx)`; `Update(route)` is `SetCost(cost)`. Ending `All`'s ctx retracts the claim.
- `BroadcastRequest.Accept(broadcast)` is `BroadcastRequest.Route(moq.RouteOptions{...})`, which returns a `*Route` at the exact path to fill and announce, or `Serve(consumer)` to answer with a broadcast you already hold under the claim's identity, without announcing it. A routed job mints its own identity unless its options name one, so a remote reader that resolved the path through the claim is reset onto the job once it announces: read such a path with `Follow`.
- `Dynamic()` on `BroadcastProducer`, `TrackProducer`, and `TrackRequest` is `Requests()`. `BroadcastDynamic` is `BroadcastRequests` and `TrackDynamic` is `TrackRequests`; every `Requests(ctx)` iterator on them is `All(ctx)`.
- `RequestedTrack(ctx)` returns `(nil, nil)` once the handler ends instead of an error.
- `TrackRequest.Abort(code)` is `Reject(code)`.
- `TrackRequests.RequestedGroup(ctx)` and `GroupRequest` are `RequestedFill(ctx)` and `Fill`: serve one by looping on `Fill.WantedChanged(ctx)` until it returns nil and calling `Accept(start)` for each group, so each write waits for its fastest reader. `GroupRequest.Sequence()` and `Priority()` are `Fill.Start()` (a `Position`), `End()`, and `Priority() (int8, error)`; `Priority()` and the new `Order()` fail with `ErrCancelled` after `Fill.Cancel()`.

### Announcements and resolving

- `AnnounceOptions.Filter` is gone, and a prefix with a leading, trailing, or doubled `/`, or any `*`, is refused: `"live/"` is `"live"`. To match a shape a prefix can't express, list the enclosing prefix and filter locally.
- `AnnounceConsumer.Next` and `All` yield an `AnnounceEvent` instead of `*AnnounceUpdate`: `AnnounceEventPresent` when a path gains a route and `AnnounceEventAbsent` when it loses its last, each with an `Announce{Prefix, Route}`, or `AnnounceEventUnknown` for an event this version cannot name yet, which a type switch skips. `Active()` is the event type, and `Captures()` is gone. A path whose route or publisher changes stays present and is not reported again.
- `RequestBroadcast(ctx, path)` is `Request(ctx, path, nil)`, `AnnouncedBroadcast(path)` is `Follow(path, nil)`, and `*AnnouncedBroadcast` is `*Following`, on `OriginConsumer` and `Client`. Pass an `*Identity` from `ParseIdentity` to refuse every other publisher. `Request` retries as covering routes change and fails as unroutable only once discovery has synced with none.
- After the first call, `Following.Available` returns `(nil, nil)` once the path goes offline, or, when pinned to an identity, once another takes over; the next call waits for whatever serves it next. Check for nil, and hold `Follow` instead of requesting the path again when its publisher restarts.
- On moq-lite, a client asks its relay about announcements only under paths something watches through `Announced`, `Request`, or `Follow`.
- Publishing, serving, or requesting a path with a leading, trailing, or doubled `/` returns an error instead of collapsing it.

```go
following, err := client.Follow("live/camera", nil)
if err != nil {
	return err
}
defer following.Cancel()
for {
	broadcast, err := following.Available(ctx)
	if err != nil {
		return err
	}
	if broadcast == nil {
		continue // offline until the next publisher
	}
	play(broadcast)
}
```

### Tracks

- `TrackInfo` is a struct of the wrapper's own. `Priority` is `int8`, higher first, and the zero value is the midpoint that 0.7 spelled `127`: subtract 128 from an old value (255 becomes 127, 0 becomes -128). `MaxAgeUs *uint64` is `MaxAge time.Duration`, and zero now serves only the live edge: set `MaxAgeUnlimited` where nil meant no limit. A nil `Timescale` now publishes untimed instead of microseconds: set `Timescale: &micros` (1000000) to keep 0.7's default. `Compression` (`moq.DeflateCompression()`) and `Refresh` are new.
- `Subscription` is a struct of the wrapper's own: `Priority`, `MaxAgeUs`, `GroupStart`, and `GroupEnd` are `Delay` and `Ranges`. `MaxAgeUs` (in microseconds, zero skipping at once) is `Delay.Max` (a `time.Duration`); `Delay.MaxUnlimited` sets no subscriber limit, and `Delay.Min` (a `*time.Duration`) is the playout delay where a live join starts. `Priority` (now `int8`, 0 the midpoint) and an optional `Order` move to each `Range`. `GroupStart` / `GroupEnd` are `Range.Start` / `End`, `*moq.Timestamp` values naming the group that contains that time, each a group's start as `moq.Unscaled(start)` in the track's timescale instead of a sequence number; a scaled one fails with `TimestampMismatch`. `End` is inclusive where `GroupEnd` was exclusive: pass the last wanted group's start, and `Ranges: []moq.Range{}` (not nil, which is the default live range) where `GroupEnd` was 0. A range with a start is a history floor whose groups never go stale, unlike a live join's `max`: to keep a live subscription's age budget above a floor, leave the range's start unset, so `delay` places it, keep any `end`, and skip groups below the floor in your read loop. The zero `Subscription{}` equals `DefaultSubscription()`. A subscription reads only the groups its ranges cover.
- `FetchGroupOptions.Priority` is `int8`.
- `TrackProducer.Name()`, `Used`, and `Unused` are gone; read the name from the request or your own state, and watch `Demand()`.
- `TrackDemand.IsUsed`, `Used`, and `Unused` are `Wanted() bool` and `WantedChanged(ctx) (bool, error)`; a publisher that refreshed on a join awaits `Refresh(ctx)`.
- `TrackConsumer.Info()` returns only the `TrackInfo`, and `Update(subscription)` returns an error.
- `TrackConsumer.RecvGroup` and `GroupsAsArrived` hand out groups already held in the subscription's order, newest first by default; 0.7 gave them in arrival order. Ask `Order: &asc` on the range, or read `Groups` / `NextGroup`, for oldest first.
- Reads skip past a group that failed for any reason, a publisher's group abort included, instead of ending the track.
- `TrackProducer.Abort(code)` is gone: call `Close()` to stop a track unfinished. To refuse a requested track with a code, call `TrackRequest.Reject(code)` before accepting it.
- A track whose producer is closed or released without `Finish` ends its readers with `ErrDropped`; closing the broadcast still ends its open tracks `Unroutable`. A finished track stays listed, with its rendition and demand, until its broadcast closes.
- `BroadcastProducer.Finish()` is gone: call `Close()`, or `media.CatalogProducer.Finish()` to end the content first.

### Groups, frames, and timestamps

Groups are keyed by their first frame's timestamp, not a sequence number, and every timestamp is an exact `moq.Timestamp{Value, Scale}` (`TimestampFromDuration`, `TimestampToDuration`, `TimestampFromScale`, and `Unscaled(key)` for an untimed track).

- `Frame.TimestampUs uint64` is `Timestamp moq.Timestamp`, required on every write: on an untimed track pass `moq.Unscaled(key)`. A write to a timed track is refused when a group's first frame rewinds behind a lower group or passes a higher one (`TimestampMismatch`), and past `2^61 - 1` microseconds (`ErrTimeOverflow`).
- `TrackProducer.AppendGroup()` is `AppendGroup(frame)`: the group starts at that first frame's timestamp, and a start at or before a held group is refused.
- `TrackProducer.CreateGroup(sequence)` is `CreateGroup(frame)` on the track's `Requests()` handle, a `*TrackRequests`; use `AppendGroup` for groups that arrive in order. Groups below a created one that the track never produced stay owed while a `TrackRequests` handle lives, and are skipped once the last one is cancelled or released. Declare groups you will not produce with `TrackRequests.SkipGroups(start, end)` (final) or `DropGroups(start, end)` (dropped as not found).
- `GroupProducer.Abort(code)` is `Abort()`, with no code: its readers end with a cancel, and a reader still owed the group asks the track's requests for it again. Call `Skip()` instead for a group that will never exist.
- `Sequence()` on `GroupConsumer`, `GroupProducer`, and `media.GroupConsumer` is `Start()`, and `TrackProducer.FinishAt(finalSequence)` takes the exclusive start past the final group. `BroadcastConsumer.FetchGroup(ctx, name, sequence, opts)` takes the group's start.
- `GroupConsumer.Frames(ctx)` is `All(ctx)`.

### Datagrams are their own tracks

`TrackProducer.AppendDatagram`, `TrackConsumer.RecvDatagram`, and `TrackConsumer.Datagrams` are gone. Create a datagram track with `BroadcastProducer.CreateDatagrams(name, &moq.DatagramInfo{...})` and write each with `DatagramProducer.Write(moq.Datagram{Timestamp, Payload})`; read with `BroadcastConsumer.Datagrams(name)` and `DatagramConsumer.Recv(ctx)` or `All(ctx)`. `Datagram.Sequence` is gone: a datagram is keyed by its timestamp, so give each one on a track a unique timestamp. Serve on-demand datagram tracks through `BroadcastRequests.Datagrams()`.

### `Allocator`

`Bandwidth` is `Allocator`, and `Reserve(track, maxBps) (*Reservation, error)` is `Reserve(demand, maxBps) *Reservation`, taking the `*TrackDemand` that `track.Demand()` returns with an error to check. `Reservation.Grant()` is `Rate()`.

### Media lives in `moq.dev/moq/media`

The root media API moves to `moq.dev/moq/media`, and format constants become constructors returning a pointer:

| 0.7 | 0.22 |
| --- | --- |
| `BroadcastProducer.PublishAudio(format, init, opts...)` | `media.NewAudioTrackProducer(broadcast, media.Named{Name: &name}, media.AudioInit{Format, Data, Label})` |
| `PublishVideo(format, init, opts...)` | `media.NewVideoTrackProducer(broadcast, target, media.VideoInit{Format, Data, Label, Hint})` |
| `PublishAudioOnTrack` / `PublishVideoOnTrack(request, ...)` | the same with `media.Requested{Request: request}` |
| `PublishVideoStream(format, opts...)` | `media.NewVideoTrackStreamProducer(broadcast, target, init)` |
| `PublishContainer(format, init)`, `PublishContainerStream(format)` | `media.NewContainerProducer(broadcast, media.ContainerInit{Format, Data})`, with empty `Data` for a byte stream |
| `SetCatalogSection(name, json)`, `RemoveCatalogSection`, `SetVideoProperties` | `media.NewCatalogProducer(broadcast)`, then `SetSection(name, value)`, `RemoveSection`, `SetVideoProperties` |
| `BroadcastConsumer.Catalog(ctx)`, `SubscribeCatalog(ctx)` | `media.CatalogSnapshot(ctx, broadcast)`, `media.NewCatalogConsumer(ctx, broadcast, 0)` |
| `SubscribeMedia(ctx, name, container, sub)` | `media.NewTrackConsumer(ctx, broadcast, media.TrackConfig{Rendition, Subscription})` |
| `FetchMediaGroup(ctx, name, sequence, container, opts)` | `media.FetchGroup(ctx, broadcast, media.GroupConfig{Rendition, Start, Options})` |
| `Resolve(ctx, reference)` | `media.Resolve(ctx, broadcast, rendition)` |
| `AudioFormatOpus`, `VideoFormatAvc3`, `VideoFormatHev1`, `ContainerFormatFmp4`, ... | `media.OpusAudioFormat()`, `media.H264VideoFormat()`, `media.H265VideoFormat()`, `media.Fmp4ContainerFormat()`, ... |
| `LegacyContainer()`, `CmafContainer(init)`, `LocContainer()` | `media.LegacyContainer()`, `CmafContainer(init)`, `LocContainer()`, plus `RawContainer()` and `CtsContainer()` |
| `Catalog`, `Video`, `Audio`, `VideoHint`, `VideoProperties`, `Dimensions`, `MediaFrame` | `media.Catalog`, `media.Video`, ... |
| `MediaProducer`, `MediaStreamProducer`, `MediaConsumer`, `MediaGroupConsumer` | `media.TrackProducer`, `TrackStreamProducer`, `TrackConsumer`, `GroupConsumer` |

- `media.TrackConfig` and `media.GroupConfig` take a `Rendition` (`media.VideoRendition(id, video)` or `media.AudioRendition(id, audio)`) and follow its `Broadcast` reference themselves; resolving a reference waits for a sibling nothing announces yet, so bound it with ctx.
- `media.TrackConsumer.Next` returns a `media.Read`: `ReadFrame{Frame}`, `ReadGap` (lost media), `ReadEnd` (the publisher stopped), or `ReadUnknown` (a kind this version cannot name yet: read past it), and nil at the end. `Frames(ctx)` is `All(ctx)`, as for `CatalogConsumer.Updates` and `media.GroupConsumer.Frames`.
- Producers drop `Name`, `Used`, `Unused`, `Seek`, and `Flush`; watch `Demand()`, and write the next frame at its timestamp to start a group there.
- A fMP4 import now publishes one Legacy frame per sample; there is no CMAF passthrough format; republish CMAF with `moq import fmp4 --cmaf`.
- `media.Video.Stalled` is `Enabled` with the meaning inverted. `Video` and `Audio` gain `Track`, `Enabled`, and video `Preference` (higher is preferred); `Audio` gains `Jitter` and `Warmup`. `Catalog` gains `Timestamp`. Update unkeyed literals.
- A `media.Container` switch needs cases for `ContainerRaw`, `ContainerCts`, and `ContainerUnknown` (skip an unknown one; subscribing fails with `ErrUnsupportedConfig`).
- A catalog that needs a newer reader fails with `ErrUnsupportedCatalog`.

### Audio lives in `moq.dev/moq/audio`

- `BroadcastProducer.EncodeAudio(name, input, output, bandwidth)` is `audio.NewProducer(catalog, audio.ProducerOptions{Input, Output, Track: &name, Bandwidth})`, where `catalog` comes from `media.NewCatalogProducer`. `ResetEpoch()` is `Reanchor()`, `Name`, `Used`, and `Unused` are gone, and `Close()` releases it.
- `AudioEncoderOutput.FrameDurationUs` is `audio.EncoderOutput.FrameDuration time.Duration` (zero takes the codec's own frame), and its `Bitrate` is `*uint64`, widened from `*uint32`. `AudioFrame.TimestampUs` is `audio.Frame.Timestamp moq.Timestamp`.
- `BroadcastConsumer.DecodeAudio(ctx, name, catalogAudio, output)` is `audio.Subscribe(ctx, broadcast, audio.TrackConfig{ID, Rendition, Output})`. `AudioDecoderOutput.MaxAgeUs` is `audio.DecoderOutput.Delay moq.Delay`; `Estimate` and `Start` are new.
- `audio.Consumer.Next` returns an `audio.Read` (`ReadFrame{Frame}`, `ReadGap`, `ReadEnd`, `ReadUnknown`) instead of a frame, and `Frames(ctx)` is `All(ctx)`.
- `OpusAudioCodec()` / `AacAudioCodec()` are `audio.OpusCodec()` / `audio.AacCodec()`, and the `AudioSampleFormat*` constants are constructors: `AudioSampleFormatF32` is `audio.F32SampleFormat()`, and likewise `U8`, `S16`, `S32`, and the `Planar` forms (`audio.F32PlanarSampleFormat()`). A `DecoderOutput` or `EncoderInput` with a nil `Format` is refused.

### Video lives in `moq.dev/moq/video`

- `BroadcastProducer.EncodeVideo(input, output, bandwidth)` is `video.NewProducer(ctx, catalog, video.ProducerOptions{Input, Output, Track, Bandwidth})`. `Write`, `Cut`, `SetBitrate`, and `Finish` take a ctx and return `ErrBusy` while another call is in flight; drop a frame that arrives then. `Name`, `Used`, and `Unused` are gone, and `Close()` releases it.
- `VideoEncoderInput.Framerate` is an exact `video.FrameRate{Numerator, Denominator}`.
- `VideoEncoderOutput` loses `Track` (now `ProducerOptions.Track`) and `Gop` (now `Join *time.Duration`, a zero refused), and `Kind` is `Backend`: `HardwareEncoder()`, `SoftwareEncoder()`, and `NamedEncoder(name)` are `video.HardwareBackend()`, `video.SoftwareBackend()`, and `video.NamedBackend(name)`, returning a `video.Backend`; `AutoEncoder()` and the `VideoEncoderKind*` aliases are gone, so leave `Backend` nil for automatic selection. `video.EncoderOutput` is now a wrapper struct rather than the raw FFI record.
- `VideoCodecH264` / `H265` are `video.H264Codec()` / `H265Codec()`, and `VideoPixelFormatRgba` / `I420` are `video.RgbaPixelFormat()` / `I420PixelFormat()`. `VideoFrame.TimestampUs` is `video.Frame.Timestamp`.
- `BroadcastConsumer.DecodeVideo(ctx, name, catalogVideo, output)` is `video.Subscribe(ctx, broadcast, video.TrackConfig{ID, Rendition, Output})`. `VideoDecoderOutput.MaxAgeUs` is `Delay moq.Delay`, and `Format` is gone: set `Surface: true` to keep the decoder's native surface. `DecoderOutput.Backend` takes the same `video.Backend` as the encoder; set `video.SoftwareBackend()` to decode H.264 with OpenH264.
- `video.Consumer.Next` returns a `video.Read` (`ReadFrame`, `ReadGap`, `ReadEnd`, or `ReadUnknown`); a `ReadFrame` holds a `*video.DecodedFrame` with `Timestamp()`, `Width()`, `Height()`, `Pixels(format)`, `Surface() (Surface, error)`, and `Close()` instead of `VideoDecodedFrame`'s fields. Call `Pixels(video.RgbaPixelFormat())` instead of reading `Data`, and `Close()` the frame when done.

### JSON lives in `moq.dev/moq/json`

- `PublishJSONSnapshot(name, opts)` is `json.NewSnapshotProducer(broadcast, track, json.SnapshotOptions{...})` over a track from `PublishTrack`, and `PublishJSONStream(name, opts)` is `json.NewStreamProducer(broadcast, track)`. The track needs a `Timescale`.
- `JSONSnapshotOptions.DeltaRatio` and `DefaultDeltaRatio` are `SnapshotOptions.Deltas *bool`: set it to false where `DeltaRatio` was 0, and publish the track with a `Refresh` ratio so a joiner gets the value restated.
- The `Compression` options are gone: publish the track with `TrackInfo{Compression: moq.DeflateCompression()}`; consumers read a compressed track with no option of their own.
- `Update(value)` and `Append(value)` take a `moq.Timestamp` on the broadcast clock: `media.CatalogProducer.Now()`.
- `SubscribeJSONSnapshot(ctx, name, opts)` is `json.NewSnapshotConsumer(broadcast, name, json.SnapshotConsumerOptions{Priority, Delay})`, which subscribes itself at a zero delay; `Next` skips every state a newer one supersedes, and `Latest(ctx)` returns the newest. `SubscribeJSONStream(ctx, name, opts)` is `json.NewStreamConsumer(track)` over `SubscribeTrack`.
- `Next` returns `*json.Timed{Value, Timestamp}` instead of `*json.RawMessage`, and `Values(ctx)` is `All(ctx)`.

### Additive

No migration: `GroupProducer.Ready(ctx, size)` (call before each `WriteFrame` so the fastest reader paces the writer), `GroupProducer.FinishAt` and `Skip()`, `TrackProducer.Largest()` and `Close()`, `TrackConsumer.Refresh`, `BroadcastConsumer.Closed` and `SubscribeMeta`, `Session.Tokens()`, `Grants()`, `Credential(token)`, `Viewers()`, `Route.SetAuth`, `Request.PeerImplementation`, `RetryOf`, `NewRateControl`, `media.NewTimebase`, `media.TrackProducer.SetEnabled`, `json.NewWindowProducer` / `NewWindowConsumer`, `audio.NewEncoder(ctx, output)` (each of its calls takes a ctx, and `Close()` releases it), `video.NewEncoder`, `audio.NewRequestedProducer` / `video.NewRequestedProducer`, `QUICConfig`'s other fields, `Versions()`, `IdleTimeoutDefaults()` (the QUIC and QMux idle timeouts to display while `QUICConfig.IdleTimeout` is nil), `ClientConfig.Implementation` and `ServerConfig.Implementation` (your own product tokens, advertised ahead of the module's), `NewOriginProducerWithConfig`, and `Cancel()` on `Reservation`, `Viewer`, `TrackDemand`, and `Fill` to release each from any goroutine.

## 0.5 -> 0.7

### The module path is `moq.dev/moq`

Import `moq.dev/moq` instead of `github.com/moq-dev/moq-go/moq`.

### Publish split by kind

`PublishMedia*` is `PublishAudio`, `PublishVideo`, or `PublishContainer`, each taking its own init.
The raw encoder paths that used to be `PublishAudio` / `PublishVideo` are `EncodeAudio` / `EncodeVideo`.

### Renames

| Before | After |
| --- | --- |
| millisecond durations | microseconds (`MaxAgeUs`, `Backoff.InitialUs`) |
| `EstimatedSendBitrate` / `EstimatedRecvBitrate` | `EstimatedSendRate` / `EstimatedRecvRate` |
| `WithTLSDisableVerify(true)` | `WithTLSVerify(false)` |
| `Announced` / `Announcement` | `AnnounceConsumer` / `AnnounceUpdate` |
| `BroadcastRequest.Abort` | `Reject` |
| `OriginOptions` | `OriginConfig` |

### Errors are structured

Protocol errors carry a `ProtocolError` (scope, wire code, kind) instead of a flattened message.
Setters return an error (`Busy` during connect or listen) instead of dropping the value.
Track and group `Finish()` keep the handle open, so a later `Abort()` can still run.
Match with `moq.ProtocolError(err)` instead of `errors.Is(err, moq.ErrProtocol)`, and read its `Kind` and `Code`.
