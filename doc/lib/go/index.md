---
title: Go
description: Idiomatic Go bindings over cgo via moq.dev/moq
---

# Go

[![Go Reference](https://pkg.go.dev/badge/moq.dev/moq.svg)](https://pkg.go.dev/moq.dev/moq)

`moq.dev/moq`: `context.Context` cancellation, Go `error` returns, and Go 1.23 range-over-func iterators over prebuilt `moq.dev/moq-ffi` static libraries (`CGO_ENABLED=1`). Targets: `linux/amd64`, `linux/arm64`, `darwin/arm64` (macOS 12.3+); `windows/amd64` is experimental.

> **Maintenance-only:** the Go wrapper receives bug fixes and compile-compatibility updates only (new features land in Rust, TypeScript, Python, C++, and C).

```bash
go get moq.dev/moq@latest
```

## Subscribe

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

## Publish

```go
import (
    moqvideo "moq.dev/moq/video"
)

// Publish encoded frames, or raw pixels with the codec inside the binding.
// opusInit, packets, pts (90 kHz ticks), and rgba come from your encoder or capture source.
// Hidden until the catalog is filled.
route, _ := client.Route("my-stream.hang", moq.RouteOptions{Hidden: true})
defer route.Cancel()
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

## Go specifics

See [What every binding can do](/lib/#what-every-binding-can-do) and [Layers](/lib/layers) for the shared API (`moq.dev/moq`, `media`, `json`, `audio`, `video`).

- **Context & lifecycle**: cancelling `ctx` cancels the underlying native work. `Session.Closed(ctx)` ends only its wait: call `Session.Cancel(code)` to disconnect at once, or `Session.Shutdown()` to drain first. Keep `Route` and `Claim` handles reachable while they should stay announced (GC reclamation withdraws them). Call `Close()` promptly on decoded `video.DecodedFrame` values. Any goroutine may `Close()` a producer or encoder: calls that race or follow it return `moq.ErrClosed`. Make one video encoder call at a time (`moq.ErrBusy` on overlap).
- **Timestamps**: exact `moq.Timestamp` (`TimestampFromScale`, `TimestampFromDuration`, or `moq.Unscaled(key)` on untimed tracks); use `CatalogProducer.Now()` for the broadcast clock.
- **Every message**: by default a raw track serves only its newest group, so a chat or event log silently loses most messages. To deliver them all, set both sides: `TrackInfo{MaxAgeUnlimited: true}` on the publisher and one `moq.Range{Start: &start}` in `Subscription.Ranges`, with `start := moq.Unscaled(0)`, on the subscriber, a range starting at time 0 on any track. Read every frame of each group from `NextGroup` or `Groups` for publish order: the track's `ReadFrame` returns only a group's first frame, and `RecvGroup` returns held groups newest first. Caches still drop idle groups (after 30 seconds by default), so this replays recent messages, not a full history.
- **Stats**: `Session().Stats()` reports `Version`, `RTT`, `EstimatedSendRateBps`, `BytesSent`, `BytesReceived`, `BytesLost`, `PacketsSent`, `PacketsReceived`, `PacketsLost`, and `DatagramsUnrouted` (`nil` when unavailable). Use `Session().RecvBandwidth()` or `Session().Viewers()` for receive-rate estimates.
- **Errors**: check `moq.IsAuth(err)` and `moq.RetryOf(err)` (`RetrySame`, `RetryReroute`, `RetryNever`). Exceeding relay [session limits](/bin/relay/config#session-and-peer) reports `ProtocolKindTooManyRequests`.

## Reference

- API reference: [pkg.go.dev/moq.dev/moq](https://pkg.go.dev/moq.dev/moq)
- Source: [`go/`](https://github.com/moq-dev/moq/tree/main/go), mirror: [moq-dev/moq-go](https://github.com/moq-dev/moq-go)
