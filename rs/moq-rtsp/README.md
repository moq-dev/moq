# moq-rtsp

RTSP camera ingest for Media over QUIC.

Pulls an IP camera's H.264 or H.265 video and AAC audio over RTSP and publishes
it into a MoQ broadcast without re-encoding. RTP rides the RTSP connection (TCP
interleaved), so run it on the camera's network and the camera needs no inbound
port. Audio the stack cannot play, such as G.711, is skipped with a warning.

`moq import rtsp` in [`moq-cli`](https://doc.moq.dev/bin/cli) wraps this crate with reconnect and
a fresh identity per session.

## Library

By default, `Client::pull` ingests one continuous session into a broadcast
and catalog you supply. Set `config.on_demand = true` before constructing the
client to let a camera idle between viewers. The initial pull learns the
catalog, including each video's first keyframe. When the last media reader
leaves, the client sends TEARDOWN and keeps the catalog available. A relay
reading only the catalog costs no camera traffic.

Demand for any media track starts a new RTSP session on the original tracks.
Video resumes at a fresh keyframe on the catalog clock. With video present,
audio waits for the first video keyframe.

A successful pull returns `(End, Finished)`. The end reason is `End::Jumped` if
the streams or decoder parameters change in on-demand mode, or if a running
session's RTP timeline jumps. A server close yields `End::Closed`. The client
never retries failures. Dropping the future stops the pull and finishes its
tracks.

A broadcast name always means the same content, so a restarted timeline must
not continue the old broadcast: finish it and publish a fresh one under a new
identity.

```rust
let client = moq_rtsp::Client::new("rtsp://admin:secret@192.168.1.64/stream1".parse()?, Default::default())?;

loop {
	// Bound what the newest groups of this camera's tracks hold in cache.
	let origin = origin.clone().with_live_edges(Some(256 << 20));
	// Each route mints a fresh identity.
	let route = origin.route("camera", moq_net::origin::RouteOptions::default())?;
	let mut catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default())?;

	// Keep finished renditions listed until the catalog closes.
	let (_end, finished) = client.pull(route.broadcast(), &catalog).await?;
	catalog.finish()?;
	drop(finished);
	route.broadcast().close();
}
```

Compatible RTCP sender reports preserve the capture offset between audio and
video. If the camera clock is wrong, the earliest arrival relative to capture
bounds a common correction. Streams with missing or incompatible reports are
timed independently. The client ignores RTP-Info until
[Retina exposes each stream's PLAY origin](https://github.com/scottlamb/retina/issues/175).

The client holds the catalog and frames for up to 5 s after the first frame.
Live arrivals can reveal a fast camera clock hidden by replayed video. The
wait ends early when every stream has a usable report and its media clock
keeps pace with arrivals for at least 250 ms. If media time advances more
than 50 ms faster or slower than arrivals over that window, the stream
starts a new window. Only frames that advance presentation time count
toward pacing. All frames still bound the capture time.

The wait also ends at 1024 frames or 32 MiB, on session end, or on a timestamp
jump. Frames before the catalog clock's zero are dropped and video starts at
the next keyframe.

The client shifts timestamps onto an existing catalog clock, including one set
by `moq_mux::catalog::Config::with_clock`. Two sessions, such as a camera's SD
and HD URLs, can publish renditions of one broadcast by sharing its catalog. Their
frames line up by wall time. Run both `pull` futures. When either returns, keep
its `Finished` handle and the other future alive through `catalog.finish()`.
Then drop both and restart the cameras on a fresh broadcast and catalog.

The client takes credentials out of the URL's userinfo before dialing. It logs
only the scheme, host and port because even the camera path can contain a
password. Errors also omit queries on relative targets and unparseable SDP
that may hold a token.

Pure Rust: RTSP and RTP depacketizing come from
[`retina`](https://github.com/scottlamb/retina).
