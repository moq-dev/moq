---
title: Go
description: Idiomatic Go over cgo via moq.dev/moq
---

# Go

[![Go Reference](https://pkg.go.dev/badge/moq.dev/moq.svg)](https://pkg.go.dev/moq.dev/moq)

`moq.dev/moq`: `context.Context` cancellation, `error`
returns, and Go 1.23 range-over-func iterators for live streams. The native
core arrives as a prebuilt static library through the `moq.dev/moq-ffi` module, so
`go get` is all it takes (`CGO_ENABLED=1`, the default on Unix). Targets:
linux/amd64, linux/arm64, darwin/arm64 (macOS 12.3+), and windows/amd64
(experimental: cgo's default MinGW toolchain doesn't yet link the MSVC-built
library, [#12345](https://github.com/moq-dev/moq/issues/12345)). Each target's
library is its own module, so a build downloads only its own, and
`go mod vendor` works.

`moq.dev/moq/media` owns catalogs, encoded imports, and container consumers.
Construct `NewAudioTrackProducer` / `NewVideoTrackProducer` from a broadcast, an init record,
and a `Named` or `Requested` target. `NewCatalogProducer` holds its broadcast weakly;
catalog writes fail with `ErrClosed` after the broadcast closes. Media timestamps are exact
`moq.Timestamp` records (`Value` at `Scale` units per second), so a 90 kHz tick survives a read and republish;
`TimestampFromScale` and `TimestampFromDuration` build one exactly; `TimestampToDuration` rounds down to a whole nanosecond.
Every write takes a timestamp, and the library never substitutes zero or now.
A raw track with a `nil` timescale is untimed: each frame carries `moq.Unscaled(key)`, its group's key, whose `Scale` is `nil`.
`TrackInfo.Compression` set to `DeflateCompression()` sends each group DEFLATE-compressed to `moq-lite-07` peers; other peers, and every reader here, get the original frames. Set it on JSON tracks.
The JSON producers' `Update`, `Append`, `Push`, and `Pop` take a final `moq.Timestamp` on the broadcast clock, the epoch every track in the broadcast shares, so their track needs a timescale.
JSON consumers return a `*Timed` holding the value and that timestamp; `SnapshotConsumer.Latest`
skips to the newest state where `Next` yields each one. A read timestamp is at the track's timescale.
Whole-frame media writes require caller time; container imports keep their own timeline handling.
Timed raw/data tracks require caller-supplied timestamps. Use `CatalogProducer.Now()` to stamp a locally
created event on the broadcast clock; reading it fixes that clock for later media producers.
Share `media.NewTimebase(broadcast)` through `ContainerInit` when several imports use one
source timeline; omitting it keeps an independent offset. Timebases belong to one broadcast
and do not keep it open; release the handle with `Close` on the calling goroutine.
`NewContainerProducer` takes chunks split anywhere, so a raw byte stream needs no other importer.
`Fmp4ContainerFormat()` splits each fragment into one frame per sample.
For arrival-order reads, decode each group from `moq.TrackConsumer.RecvGroup` with
`media.NewGroupConsumer` and the track's catalog `Rendition`; frames carry container media time as they land. `media.FetchGroup`
fetches and decodes one past group.

```bash
go get moq.dev/moq@latest
```

```go
import "fmt"
import "log"
import "moq.dev/moq"
import moqmedia "moq.dev/moq/media"

// Subscribe. The iterator is live, so run it in its own goroutine.
client, err := moq.Dial(ctx, "https://relay.example.com", moq.ClientConfig{
    TLS: moq.ClientTLS{Roots: []string{"ca.pem"}},
})
if err != nil {
    log.Fatal(err)
}
defer client.Close()

announced, err := client.Announced(moq.AnnounceOptions{Prefix: "live"})
if err != nil {
    log.Fatal(err)
}
for event, err := range announced.All(ctx) {
    if err != nil {
        if moq.IsShutdown(err) { break }
        log.Fatal(err)
    }
    // A path stays present across publisher restarts: hold client.Follow(path, nil) to be
    // handed each new run, with Available returning nil while the path is offline.
    present, ok := event.(moq.AnnounceEventPresent)
    if !ok {
        continue // AnnounceEventAbsent or AnnounceEventUnknown
    }
    ann := present.Announce
    // Prefix stays origin-relative.
    fmt.Printf("prefix: %v\n", ann.Prefix)
    broadcast, err := client.Request(ctx, ann.Prefix, nil)
    if err != nil {
        log.Fatal(err)
    }
    catalog, err := moqmedia.CatalogSnapshot(ctx, broadcast)
    if err != nil {
        log.Fatal(err)
    }
    fmt.Printf("%+v\n", catalog)
}
```

```go
import (
    moqvideo "moq.dev/moq/video"
)

// Publish encoded frames, or raw pixels with the codec inside the binding.
// opusInit, packets, pts (90 kHz ticks), and rgba come from your encoder or capture source.
// Hidden until the catalog is filled; keep the route reachable while publishing.
route, _ := client.Route("my-stream.hang", moq.RouteOptions{Hidden: true})
broadcast := route.Broadcast()
audio, _ := moqmedia.NewAudioTrackProducer(broadcast, moqmedia.Named{}, moqmedia.AudioInit{Format: moqmedia.OpusAudioFormat(), Data: opusInit})
for i, packet := range packets { // 20 ms of Opus each
    timestamp := moq.TimestampFromScale(uint64(i)*960, 48_000) // on the Opus sample clock
    _ = audio.WriteFrame(moq.Frame{Payload: packet, Timestamp: timestamp}) // five fill a 100 ms group
}

track := "camera"
catalogProducer, _ := moqmedia.NewCatalogProducer(broadcast)
video, _ := moqvideo.NewProducer(ctx, catalogProducer, moqvideo.ProducerOptions{
    Input: moqvideo.EncoderInput{Format: moqvideo.RgbaPixelFormat(), Width: 1280, Height: 720, Framerate: moqvideo.FrameRate{Numerator: 30000, Denominator: 1001}},
    Output: moqvideo.EncoderOutput{Codec: moqvideo.H264Codec()},
    Track: &track,
})
_ = route.Announce()
// Wait for a viewer to request the first video group.
demand, err := video.Demand()
if err != nil { panic(err) }
if err := demand.Refresh(ctx); err != nil { panic(err) }
_ = video.Write(ctx, moqvideo.Frame{Timestamp: moq.TimestampFromScale(pts, 90_000), Data: rgba})
_ = audio.Finish()
_ = video.Finish(ctx)
<-viewerDone  // Your app signals when the viewer finishes reading.
broadcast.Close()
```

Raw video encoders take an exact numerator/denominator frame rate, such as 30000/1001. A video encoder or producer call blocks until the codec takes the picture, one at a time per object: a call made while another is in flight fails with `moq.ErrBusy`, so a capture callback that outruns the encoder drops frames rather than queueing them. Ending a call's `ctx` stops only the wait: the codec still takes the picture, and the encoder stays usable once it has. Producer options hold input, codec settings, track naming, and optional session bandwidth ownership; standalone encoders take only codec settings. For simulcast, give each rendition the next one down as `Lower`: it stops encoding, advertised as disabled, while its bandwidth grant cannot fund it, and resumes once the grant recovers. A rung only disables while the session probes for bandwidth, which on native transports takes kuic with BBR3. A pre-encoded video track takes `Lower` in its `media.VideoInit` too, a `*media.TrackProducer` or `*media.TrackStreamProducer`, which only places it one priority below; follow its reservation with `RateControl`, and while it reports disabled, drop the frames, call `SetEnabled(false)` after a `Discontinuity()`, and `SetEnabled(true)` on the keyframe that resumes it. A `TrackStreamProducer` finds its own frames: `SetEnabled(false)` drops what is written to it, and after `SetEnabled(true)` it resumes at the stream's next keyframe.

## Things to know

The rest of the [shared feature list](/lib/#what-every-binding-can-do) maps
one to one; the API reference has the names, and [Layers](/lib/layers)
shows which module holds each.

- **Context cancellation.** Every call that can block takes a `context.Context` first, and cancelling it tears down the native work, not just your wait, except for the raw video calls, whose codec work finishes (see above). A call (`Request`, `Next`, `ReadFrame`, `Server.Accept`) aborts alone and leaves its object usable; a range loop over a consumer's stream or a `Claim` cancels it when its context ends (a break leaves a claim advertised), while `Server.All` leaves the listener open.
- **Keep owners reachable.** An origin from `moq.NewOriginProducer` has no `Close`. It ends when the garbage collector reaches its last owner (each producer, `Route`, and `Claim`), and its consumers then fail with `moq.ErrClosed`. A `Route` or `Claim` the collector reclaims is retracted, so keep it reachable while it should stay announced, or end it with `Cancel()`.
- **Bandwidth ownership.** An encoder you manage can reserve a share of the session's bandwidth. Reuse its reservation when the ceiling changes; before abandoning or replacing it, call `Update(0)` to return its share and automatic probe ceiling without waiting for garbage collection. The track can stay subscribed and the reservation can be reused.
- **Audio groups by time.** Video groups at its keyframes; audio closes a group on the frame that brings it to about 100 ms, so a relay keeps one stream (group) per 100 ms rather than one per packet. Frames forward as they are written either way. `Cut()` closes a group early, such as at a segment boundary.
- **Timeline breaks.** On a seek or pause, call `Discontinuity()`, then keep timestamps moving forward and resume video on a keyframe.
- **Media reads.** `media.TrackConsumer`, `audio.Consumer`, and `video.Consumer` return a `Read` in order: `ReadFrame`, a `ReadGap` where media was lost, a `ReadEnd` where the publisher stopped its encoder, or a `ReadUnknown` this version cannot name yet, which a reader skips. A gap breaks continuity. An encoder end is not stream EOF: following frames before its endpoint are the old encoder's drain; the first at or past it starts fresh. Decoders default to `media.DecodeStartOldest`, which reaches back as far as the maximum delay (zero by default) plus any audio warmup allows. Set `Delay: moq.Delay{MaxUnlimited: true}` in the decoder output to decode every cached group. Live players use `Start: media.DecodeStartLatest` to join at the playout delay plus any audio warmup, subject to the same limits.
- **Decoded frames hold decoder buffers.** `Close` each `video.DecodedFrame` promptly, or the decoder stalls. `Resize` is best effort, so read each frame's `Width()` and `Height()`.
- **Closing.** `client.Close()` drains for up to one second and returns an error on failure. `session.Shutdown()` requests that drain immediately; `session.Closed(ctx)` waits for its result, and `session.Cancel(code)` closes at once. A drain requested after a cancel reports the cancel's error. Finish or close live tracks first. moq-lite-05 and newer wait for the peer to receive finished tails; older Lite versions and IETF wait only for transport ACKs.
- **Ending cleanly.** When the input ends, finish every track, then call `Finish()` on its `media.CatalogProducer` to finish the catalog, which ends the content. The broadcast stays announced and keeps serving the finished tracks, so a subscriber still catching up can drain them, until `broadcast.Close()` takes it offline. How long to keep it up is yours to decide. A track still open at the close ends with `Unroutable` (`Internal` over moq-transport, which has no such code), and one released without a finish ends cleanly while nobody reads it; a reader still reading reads `Dropped` as below unless a request handler served the track: then the next request for the track serves the reader while a request handler is live. That handler must accept it with the info the track was first accepted with: another info ends the track with `MalformedTrack`. Serve an encoder's track with `video.NewRequestedProducer` or `audio.NewRequestedProducer`, given the request and the options the track was first served with: `MalformedTrack` catches only a changed track info, not changed codec settings, which its readers decode with. Published upfront, with no handler, or once the producer serving that request is released too before another reader joins, the reader reads `Dropped` (`moq.ErrDropped`) in process, or `Internal` across the wire. A media container producer is the exception: finish it, since releasing it unfinished ends its tracks with `Dropped`. A JSON stream or window is renewed like any other track, but a next producer would start its records over, so don't release and recreate one a reader may still want under the same name: keep its producer while idle, or publish a fresh one under a new name or broadcast. Readers follow a publisher's runs by announcement, not by that error: see [identity and recovery](/concept/identity).
- **Stats.** `Session().Stats()` reports `RTT`, `EstimatedSendRateBps`, and the byte and packet counters (`BytesSent`, `BytesReceived`, `BytesLost`, `PacketsSent`, `PacketsReceived`, `PacketsLost`), and `DatagramsUnrouted`, the datagrams received for a subscription with no datagram track, reported only on moq-lite 05 and later, which carry datagrams. A field is nil when the transport does not report it, which is not the same as zero. `Version` names the negotiated protocol. `Dial` returns once the first session is established, and returns the first dial's error instead, such as a refused credential; it never retries that dial. After that, read `Session().State()` and wait with `StateChanged(ctx, state.Revision)` to observe reconnects. Hold the owned `BandwidthConsumer` returned by `Session().RecvBandwidth()` to receive bandwidth estimates. `Rate()` reads the current estimate in bits per second and `RateChanged(ctx)` waits for a new one. Calling `Cancel()` on the last consumer stops PROBE; the session and stats snapshots do not request it. Client consumers survive reconnects and report no estimate while disconnected.
- **Viewers.** `Session().Viewers()` divides the connection's receive estimate among the broadcasts you watch, max-min fair by each one's ceiling. `Watch(maxBps)` returns a `Viewer` claiming up to what the largest rendition the player would switch to needs; `Rate()` reads its slice in bits per second, nil while there is no estimate, so hold the current selection. `Update(maxBps)` changes the ceiling, such as when the catalog enables or disables a rendition. Holding a viewer requests PROBE, and the session sends the viewers' summed ceilings as the PROBE target; `Close()` it once the broadcast stops being watched, from the goroutine that last used it. `SetTarget(&bps)` sends another target, zero sends none, and nil follows the viewers again. `Watch`, `Update`, and `SetTarget` return `moq.ErrOutOfRange` when the ceilings or the target would pass 2^53 - 1 bps, the most a PROBE target carries. Client viewers survive reconnects and read nil while disconnected.
- **Authorization.** On `moq-lite-07`, the default, `Session().Grants()` returns a `GrantConsumer`: `Grant()` is the `Grant` the relay sent back, nil until it answers and while a client session reconnects, and `Changed(ctx)` waits for the next one. `Cancel()` it when done.
- **Tokens.** Set `ClientConfig.Tokens` instead of putting the credential in the URL. The first is the connection credential, sent in SETUP and, while an offered version can't carry it there (lite before 07), as the URL's `?jwt=`; each other token widens the grant over AUTH. `Session().Tokens().Set(...)` replaces a client session's tokens before they expire: the next dial presents them, a live AUTH session at once. `Answered(ctx)` returns nil once the relay accepts them, or its refusal with the relay's code. A `?jwt=` already in the URL stays the connection credential, which is how to reach a relay older than this release. Use `tokens.Watch(token)` to follow one token's verdict and grant. `Status()` reads the current status, and `Changed(ctx)` waits for a later change. `All(ctx)` iterates the snapshot and each change. For a per-request token, `Session().Credential(token)` returns a `Credential` that `Route.SetAuth` or `Claim.SetAuth` names (nil for none); setting a new one renews the announcement in place. Only the session that minted it carries it, a client session across its reconnects; another session announcing the same route uses its own scope. On moq-transport `Answered` resolves at once, since only the request carries the token; on moq-lite the token rides AUTH instead (07 only, unsupported before), so `Answered` is the peer's verdict and the grant joins the whole session's, not only the named route's. `Answered(ctx)` returns the verdict, and `Cancel()` withdraws it unless a route or claim still names it.
- **Errors.** Read diagnostic payloads from `Reason` and structured protocol failures from `Details`.
- **Catalog timing.** Each catalog from `CatalogConsumer.Next` carries the `Timestamp` it takes effect at on the broadcast's media timeline. `NewCatalogConsumer(ctx, broadcast, 0)` reads only the newest catalog; a player that holds each update until its media reaches that time passes its playout delay instead, and reads in order every update it may still need.
- **Disabled renditions.** Audio and video convenience decoders reject a catalog configuration with `enabled: false`. Select an enabled rendition from the latest catalog before opening a decoder. Among the video renditions you can decode, prefer the highest `Preference`; `0` is the default and `-1` marks a compatibility transcode. Audio and video subscribe setup returns `moq.ErrUnsupportedConfig` when the decoder refuses the codec, layout, or description; a player can then try its next ranked rendition. Decoder faults and later peer or decode failures do not report that setup refusal.
- **Server isolation.** `moq.Listen` gives each accepted session its own origins, so sessions see nothing of each other. To serve broadcasts to every session, set an origin as `ServerConfig.Publish` and create routes on it; set the same one, created with `Proxy` (see Relaying), as `ServerConfig.Consume` to let sessions see each other's broadcasts. `Request.Reject(ctx, code)` sends `code` as an application error, while `RejectUnauthorized(ctx)` refuses the client's credentials, which it reports through `moq.IsAuth`.
- **Subscription defaults.** A zero `moq.Subscription{}`, a nil `*Subscription`, and `moq.DefaultSubscription()` all mean moq-net's defaults, whose zero `Delay` states no target latency and skips a superseded group at once, so it starts at the newest group. Set `Delay.MaxUnlimited` for no subscriber limit, which reaches back to the oldest group held, and set `Delay.Min` to join that far behind the live edge instead. Decoders take the same `moq.Delay`.
- **Track demand.** Obtain a dynamic track request’s `Demand()` before accepting it to watch subscribers through the handoff to its producer. The watch does not keep the track alive and ends when the track closes or the request is rejected. Raw tracks and audio retain recent writes for late subscribers. A video encoder with no lower rendition drops unwatched writes and closes until the next viewer. Wait for demand before feeding a finite clip. To end a track nobody wants, call `Close()` on its producer, on the calling goroutine, once `WantedChanged` returns false; a subscriber that joined since reads `Dropped`, unless the producer served a track request and a request handler is live, which the next request for the track then serves.
- **Group refresh.** `demand.Refresh(ctx)` returns once a subscriber asks for a new group: the first group of a track with none, or a join judged by `TrackInfo{Refresh: moq.TrackRefresh{Ratio: ..., Interval: ...}}`. Write a group starting with a keyframe or snapshot, which answers it, then wait again. The ratio asks on a join once the newest group has grown past that many times its first frame; the interval has a request wait until the newest group is that old, which caps how often you make groups however many subscribers ask. A subscriber asks with `consumer.Refresh(ctx)`, which returns once the request is sent (forwarded upstream, or read by a local publisher); cancelling `ctx` first withdraws it.
- **Relaying.** An origin that relays between sessions, such as one a server takes as both `publish` and `consume`, needs `proxy`: `moq.NewOriginProducerWithConfig(moq.OriginConfig{Proxy: true})`. On moq-lite-07 an origin otherwise sends a peer only the broadcasts published on it, not those it learned from its other sessions; older versions forward both either way.

## Runtime

Native I/O and background tasks run on a Tokio worker pool. Calls awaited by the
host still poll in place; independent native wake callbacks can run concurrently.
The generated bridge synchronizes wakeups before resuming the awaiting goroutine.
Application goroutines remain responsible for serializing their own shared state.
A panic in a native background task reaches the pending and later fallible calls
of every object that depends on it as a task error; other objects keep running.

A session closed for exceeding the relay's request caps reports the protocol
kind `ProtocolKindTooManyRequests`. Reduce
the simultaneous announcements or subscriptions, or ask the relay operator
to adjust the [session limits](/bin/relay/config#session-and-peer), before
reconnecting with the same workload.
A session closed because its credential expired reports `ProtocolKindExpired`, and a request refused for an expired token raises `moq.ErrExpired`; refresh the token before retrying. Malformed credentials report `ProtocolKindMalformedAuthToken`; correct the token before reconnecting with it.
A catalog that needs a newer moq-hang draft than this build reads raises `moq.ErrUnsupportedCatalog`; upgrade the library to read it.
`moq.RetryOf(err)` says whether asking the same source again may succeed (`RetrySame`), only another route can (`RetryReroute`), or it never will (`RetryNever`); check `moq.IsAuth` first, since a session closed for its credentials answers `RetrySame`.

## Reference

- API reference: [pkg.go.dev/moq.dev/moq](https://pkg.go.dev/moq.dev/moq)
- Source: [`go/`](https://github.com/moq-dev/moq/tree/main/go); `just go check` builds and tests locally
- Published wrapper source: the [moq-dev/moq-go](https://github.com/moq-dev/moq-go) mirror. The raw bindings and static libraries it requires, `moq.dev/moq-ffi`, need no extra step: `go get` fetches them through proxy.golang.org or with `GOPROXY=direct`
