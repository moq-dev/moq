# moq.dev/moq

Ergonomic Go bindings for [Media over QUIC](https://datatracker.ietf.org/doc/draft-lcurley-moq-lite/): real-time pub/sub with built-in caching, fan-out, and prioritization.

This is the package most callers want. It wraps the raw [`moq.dev/moq-ffi`](https://github.com/moq-dev/moq/tree/main/go/ffi) bindings in idiomatic Go: `context.Context` cancellation, Go `error` returns, and Go 1.23 range-over-func iterators (`iter.Seq2`) for streams.

The import path is a vanity path: moq.dev serves a `go-import` meta tag pointing
the go command at the [moq-dev/moq-go](https://github.com/moq-dev/moq-go) mirror,
so the module can move without breaking consumers. The package sits at the module
root, which is why `import "moq.dev/moq"` binds `moq` with no alias.

The module is versioned independently of the native core. CI re-publishes it on
every `moq-ffi-v*` tag with its `require` bumped to the newest `moq.dev/moq-ffi`,
so `go get moq.dev/moq@latest` always pulls the latest native core.

## Install

```bash
go get moq.dev/moq@latest
```

`CGO_ENABLED=1` is required (the default on Unix); the prebuilt `libmoq_ffi.a` comes transitively from `moq.dev/moq-ffi`, so there is no Rust toolchain or shared-library setup.

## Quick start

```go
import (
	"context"
	"fmt"
	"log"
	"moq.dev/moq"
)

ctx := context.Background()

client, err := moq.Dial(ctx, "https://relay.example.com", moq.ClientConfig{})
if err != nil {
	log.Fatal(err)
}
defer client.Close()

announced, err := client.Announced(moq.AnnounceOptions{Prefix: "demos"})
if err != nil {
	log.Fatal(err)
}
for event, err := range announced.All(ctx) {
	if err != nil {
		if moq.IsShutdown(err) {
			break
		}
		log.Fatal(err)
	}
	switch event := event.(type) {
	case moq.AnnounceEventPresent:
		// Prefix stays origin-relative; Captures reports wildcard matches.
		fmt.Println("broadcast online", event.Announce.Prefix)
	case moq.AnnounceEventAbsent:
		fmt.Println("broadcast ended", event.Announce.Prefix)
	}
}
```

The listing reports only whether each path is present. A restarted publisher or another
identity taking the path over keeps it present: to read the broadcast across them, hold
`client.Follow(path, nil)` and read each new identity from `Available`, which returns nil
while the path is offline.

## Common APIs

`Dial` takes a `ClientConfig` whose names and nesting mirror moq-ffi's
`MoqClientConfig`. Client TLS is configured in `ClientConfig.TLS` with `Roots`,
`SystemRoots`, and `Fingerprints`; set `Cert` and `Key` for mTLS.
Use fingerprints with `Server.CertFingerprints()` when
pinning a generated self-signed certificate.

`Client.Session().Transport()` returns the negotiated transport, or `nil` while
disconnected or after the session closes. A reconnect can change the transport.

`Client.Session().Stats()` returns a connection stats snapshot. Fields are nil
when the transport backend does not report that metric yet.

An encoder you manage can claim a share of `Client.Session().Allocator()` with
`Reserve(demand, maxBps)`, using the track's `Demand()`. Keep one reservation and change its ceiling
with `Update(maxBps)`. Call `Update(0)` before abandoning or replacing it to
return its share and automatic probe ceiling immediately, even while the track
stays subscribed. A later update can resume the same claim; `Cancel()` releases
it for good. While the track
stays open, dropping the Go reference alone leaves release to garbage collection.

A player divides the receive estimate among the broadcasts it watches with
`Client.Session().Viewers()`. `Watch(maxBps)` claims up to what the largest
rendition it would switch to needs; the viewer's `Rate()` is its slice, nil
while there is no estimate, and `Update(maxBps)` changes the ceiling. The
session sends the viewers' summed ceilings as its PROBE target, which
`SetTarget` overrides. Ceilings or a target summing above 2^53 - 1 fail with
`moq.ErrOutOfRange`. Holding a viewer requests PROBE, so `Close()` it, or
`Cancel()` it from another goroutine, once the broadcast stops being watched.

`Listen` takes a `ServerConfig` mirroring moq-ffi's `MoqServerConfig`, as `ClientConfig`
does. It gives each accepted session its own origins unless `ServerConfig.Publish` or
`ServerConfig.Consume` shares one; create routes on a shared publish origin to serve
them to every session. `ServerConfig.QUIC` takes the same `QUICConfig` as `ClientConfig.QUIC`.
Both configs take an `Implementation` of your own `name/version` tokens, advertised
ahead of `moq-go`'s.
Incoming server requests expose the query-free `Path()` before `Accept()`. It
is consistent across transports and returns an empty string for the root or
missing path. `Query()` returns the encoded query and may contain credentials.
`Reject(ctx, code)` refuses a request with an application code, and
`RejectUnauthorized(ctx)` refuses its credentials.

Media lives in `moq.dev/moq/media`. `NewAudioTrackProducer` / `NewVideoTrackProducer`
take a broadcast, a `Named` or `Requested` target, and an `AudioInit` / `VideoInit`.
A `Named` target chooses a track name or lets the importer derive one; a `Requested`
target takes over a subscriber's pending request. A duplicate name fails.
`VideoInit.Hint` seeds fields the bitstream cannot supply. `NewContainerProducer` demuxes
a container from chunks split anywhere, such as a byte stream, into its own tracks.
Share `NewTimebase(broadcast)` in its `ContainerInit` for containers on one source
timeline; omitting it gives each an independent offset. Timebases belong to one broadcast and do not keep it open. Call `Close` to
release the timebase handle on the calling goroutine.
`NewCatalogProducer` owns catalog properties and sections, and keeps its broadcast live as a track producer does.
`NewCatalogConsumer`, `NewTrackConsumer`, and `FetchGroup` read
catalog snapshots, live media, and one fetched media group. The last two take a `Rendition`
(`VideoRendition` or `AudioRendition`: a catalog ID and its config) and follow its broadcast
and track themselves. `NewGroupConsumer` takes one too, decoding a raw group, such as one from
`moq.TrackConsumer.RecvGroup` for arrival-order reads, with its container and media role.
Frames carry exact `moq.Timestamp` records; `Demand()` owns track names and subscriber waits.

`BroadcastProducer.Requests()` accepts subscriber-requested tracks. Call
`TrackRequest.Accept()` for raw tracks, or pass the request as `media.Requested`
so the media importer selects the timescale.

JSON tracks live in the `moq.dev/moq/json` subpackage, mirroring the `moq-json` crate.
Import it under an alias next to `encoding/json`.
`NewSnapshotProducer` / `NewStreamProducer` take over a `TrackProducer` and advertise it
in the broadcast's catalog. Each consumer takes the `BroadcastConsumer` and track name and
subscribes itself: `NewSnapshotConsumer` at its `SnapshotConsumerOptions`, the others with an
optional `*moq.Subscription`. Snapshots carry lossy latest state; streams
carry every record in order. `NewWindowProducer` / `NewWindowConsumer` carry a sliding window
of records a reader can join at any point; the catalog has no window mode, so the producer
takes only the track. Producers accept any `encoding/json` value; consumers return
`json.RawMessage` so callers choose their own decoded type.
`Update` / `Append` / `Push` / `Pop` take a final `moq.Timestamp` on the broadcast clock, so their track needs a timescale.
Raw tracks with a nil timescale are scale-less: each frame's timestamp is `moq.Unscaled` at its group's key.
Timed tracks require matching timestamps; build one with `moq.TimestampFromScale` or `moq.TimestampFromDuration`.
`media.CatalogProducer.Now()` samples and fixes the broadcast clock, the epoch every track in the broadcast shares; stamp media and JSON from it.
Opaque bytes go on a plain `TrackProducer`.

```go
import (
	moqjson "moq.dev/moq/json"
	moqmedia "moq.dev/moq/media"
)

route, _ := client.Route("room", moq.RouteOptions{Hidden: true})
defer route.Cancel()
broadcast := route.Broadcast()
// Every JSON write is stamped, so the track is timed. JSON is small and repetitive, so
// compress it on the wire.
scale := uint64(1_000)
track, _ := broadcast.PublishTrack("status", &moq.TrackInfo{Timescale: &scale, Compression: moq.DeflateCompression()})
status, _ := moqjson.NewSnapshotProducer(broadcast, track, moqjson.SnapshotOptions{})
catalog, _ := moqmedia.NewCatalogProducer(broadcast)
now, _ := catalog.Now()
_ = status.Update(map[string]any{"viewers": 42}, now)
_ = route.Announce()
```

Snapshot and window producers take `SnapshotOptions` or `WindowOptions`; the stream producer and
the stream and window consumers take only the track. Every consumer reads a compressed track like a
plain one.

## Errors

All FFI errors come back as the `moq.Error` type. The error variants are
re-exported as sentinels (`moq.ErrClosed`, `moq.ErrUnauthorized`, ...) so you can
`errors.Is` against them without importing `moq.dev/moq-ffi`. Variants added since
0.23 have none: a refused dial, a timestamp that does not fit its track, and a taken
track name match no sentinel, and `moq.RetryOf` answers `RetryNever`. Helpers cover the
common cases: `moq.IsShutdown(err)` (a stream ended because it was cancelled or
the session closed, i.e. not a real failure), `moq.IsAuth(err)` (HTTP
401/403, an expired or malformed token, or a protocol refusal), and
`moq.RetryOf(err)` (`RetrySame`, `RetryReroute`, or `RetryNever`: whether asking
again may succeed). `moq.ProtocolErrorOf(err)` returns the peer's protocol code.
These ask moq-ffi, so every binding classifies alike, and a sentinel you return
yourself, bare or wrapped with `%w`, gets the same answer as the native error.

Every call that can block takes a `context.Context` and aborts cleanly when it is
cancelled, leaving nothing running in the background. A one-shot call (a subscribe,
a fetch, `Request`, `media.Resolve`, `WantedChanged`, `Server.Accept`, `Session.Closed`) aborts on
its own and leaves the object usable, a stream read included; a range loop over a consumer's stream or a `Claim` cancels it when its context ends (a break leaves a claim advertised), while `Server.All` leaves the listener open.
See the package doc for details.

## Raw datagrams

Create a separate live track with `BroadcastProducer.CreateDatagrams(name, info)` and
subscribe with `BroadcastConsumer.Datagrams(name)`. `DatagramProducer.Write(Datagram)`
keys each datagram by its timestamp (on a scale-less track, a bare `moq.Unscaled(key)`), and `DatagramConsumer.Recv(ctx)` or
`All(ctx)` reads in arrival order. Stream tracks of the same name are independent.
Watch aggregate subscriber demand with `Priority()` / `PriorityChanged(ctx, last)`, and
serve on-demand datagram tracks with `BroadcastRequests.Datagrams()`.
Keep payloads well below the path MTU. Delivery requires a datagram-capable transport and
lite-05 or newer; there is no stream fallback.

On lite-05/06, a local datagram handler is asked for an on-demand name without waiting
for the stream handler, and answers it unless a stream track of that name is published. A
relayed broadcast asks its upstream for the datagram track only once the stream track is
not found. lite-07 uses independent requests.

## Versioning

`VERSION` holds the human-owned `MAJOR.MINOR` line (the wrapper API version). Bump it in a PR only for a breaking change to the wrapper's own API. The patch number is derived by CI from the existing mirror tags, so every release (whether triggered by a wrapper change or by a new `moq.dev/moq-ffi`) just takes the next patch on that line.

The committed `go.mod` carries a `require moq.dev/moq-ffi v0.0.0` **placeholder**. Do not "fix" it or add a `replace`: `just go check` injects a local `replace` to the freshly-generated bindings, and CI rewrites the `require` to the latest published `moq.dev/moq-ffi` at release time. Because Go resolves to the maximum version across the build graph, that `require` is a floor. Consumers always get an ffi at least as new as the wrapper was built against.

## Local development

Run `just go check`: it builds `moq-ffi` for the host, regenerates the bindings, stages both modules into `dist/` with a `replace` wiring the wrapper to the local ffi, and runs `go vet` and `go test -race`. See [../ffi/README.md](https://github.com/moq-dev/moq/blob/main/go/ffi/README.md) for the `uniffi-bindgen-go` install.
