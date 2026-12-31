# Migrating the C++ MoQ package

## 0.22 -> 0.23

### Finished media follows catalog history

A finished media track with a known end now stays available to late subscribers only while the catalog retains it.
The catalog keeps at most 64 finished tracks and checks their max age as media advances or tracks change.
Eviction ends demand, removes the catalog entry and frees the name. Existing readers can drain their data.
A lookup by name can still read cached groups or reach a live track request handler.
Use a new name for new content even after eviction.

Finished raw tracks, JSON windows and media without a known end still stay until broadcast close.
JSON snapshots and streams finished without an end still leave at finish.

### Finishing and cutting media takes an end ([#15079](https://github.com/moq-dev/moq/pull/15079))

`MediaTrackProducer::cut`, `MediaTrackProducer::finish` and `VideoProducer::finish` take a `std::optional<Timestamp>`: the exclusive end of the media, or `std::nullopt` as before. A finish's end has to be later than every frame's timestamp, or at least that frame's end when it has a duration, as Opus does. A cut's end only has to reach every frame's timestamp in the group: one right at the greatest closes the group without saying where the track ends. When a finish omits it, the end is known only from the last frame's duration, as with Opus, or a last `MediaTrackProducer::cut` with an end past that frame. Otherwise the track stays until broadcast close, as video does: no end is guessed from its framerate. Byte-stream producers take none, as their input carries no timestamps.

### Track consumers split by read order

Regenerate the bindings. `moq::TrackConsumer` now exposes arrival-order `recv_group` only. Use `subscribe_track_ordered` or `consume_ordered` to obtain `moq::OrderedTrackConsumer` for `next_group` and `read_frame`.

TLS and WebSocket configuration now use generated tagged variants. Use `ClientTrust::kSystem`, `kRoots`, `kFingerprints`, or `kInsecure`, pair client credentials in `TlsKeyPair`, choose `ServerTls::kFiles` or `kGenerate`, and choose `WebSocketConfig::kEnabled` or `kDisabled`. Empty selections fail during configuration.

### Server binds in its async constructor

`Server::init(config)` followed by `server->listen()` is now
`Server::listen(config).get()`. Read `local_addr()` synchronously and call
`cert_fingerprints()` without handling an error. `cancel()` still releases the bound socket.

### Video encoder settings

Rebuild the package and its consumers together. The new trailing fields
`VideoEncoderInput::color` and `VideoEncoderOutput::preset` default to
`std::nullopt`, preserving inferred color and low latency. Call `name()` and
`applied()` on the encoder or producer to see which backend and controls
took effect. On a producer, check the optional inside each successful result
because an idle or disabled rendition can release its encoder.

## 0.22

### First release

There is no published C++ package to migrate from. Start with the current headers and examples, and build the wrapper, generated bindings, and native library together.
The underlying generated API follows the [moq-ffi migration guide](../../rs/moq-ffi/MIGRATE.md).
