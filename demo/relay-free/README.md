# Relay-free MoQ

```sh
just relay-free
```

The demo prepares a software H.264 encoder and streams a CPU-rendered 3D scene at
25 fps. The viewer shows the producer's output resolution, target frame rate,
and generation rate sampled about once per second. Focus the scene to move
with WASD and look with the arrow keys or by dragging. The producer listens
on loopback and generates a certificate whose
fingerprint the browser pins. Use a Chromium build with WebTransport and H.264
WebCodecs support. The viewer defaults to `http://127.0.0.1:4444`. A `producer`
override must use the same loopback address with an explicit port other than
80 so the HTTPS upgrade preserves the port. Chromium blocks HTTP requests on
some ports, including 10080, even when the producer can listen on them. This
prevents the viewer from fetching the certificate fingerprint. If that happens,
restart with `just relay-free` and remove the `producer` override to use port
4444 on both sides.

The producer accepts up to four simultaneous viewers. Each gets a separate
scene and software encoder. Closing a viewer frees its slot once any
in-flight render or encoder operation finishes. Movement follows
elapsed time between frames, capped at 250 ms so a pause cannot cause a large
jump. The producer continues reading controls while rendering.

Each browser connects directly to the Rust producer over WebTransport. The browser
publishes JSON snapshots on the `control` track under `viewer/relay-free` and
subscribes to `world.hang` for video. Both flow over the same MoQ session. A snapshot
contains a sequence number, the held key codes, and cumulative pointer movement.

The producer writes the latest applied input sequence into the generated video.
The first two cells are white and black references. The following 32 cells
encode the sequence from its least significant bit to its most significant bit.
The viewer reads it after drawing the frame and measures elapsed time from the
browser input event using the browser's monotonic clock. Input-to-canvas ends
when the frame is drawn. Inputs superseded before a matching frame is drawn do
not get a sample.

The latency breakdown joins producer timings from the `frame-timing` track to the
painted picture by presentation timestamp and input sequence. Frame wait runs
from receipt of the input snapshot to the start of that frame. Scene generation
includes pixel conversion, and encode + publish includes the encoder and mux.
The browser measures jitter buffer as time before submitting the received frame
to WebCodecs plus any playout wait after decode. Decode ends at the WebCodecs
output callback. Canvas render includes the wait for the next draw and the draw
itself. The producer includes recent frame timings in each snapshot so the
viewer can match a later picture when it skips the first picture for an input.
QUIC RTT is the server's smoothed estimate for the same connection.
Timing residual subtracts the stage timings and the QUIC RTT estimate from
input-to-canvas. It is signed and can include event dispatch, transport variation,
or overlapping timing boundaries.
After rebuilding the demo, restart any previous producer before testing the
browser panel. If the timing track is unavailable, the page still shows the
locally measured stages.

## Connect a model backend

The producer instantiates `Grid` from the CPU scene in `scene.rs`. To use a
world model, implement the `Renderer` trait in `src/main.rs` for an adapter
to the inference runtime, then pass that adapter to the producer's
`publish_video` loop in place of `Grid`. Feed the received controls and frame
interval to the model, write its packed RGB output into the provided pixel buffer,
and return whether those controls affected the picture so the input marker
stays correlated with the displayed result. The producer loop applies the
marker and handles H.264 encoding, MoQ publishing, and timing.

The current binary selects the grid in code. A runtime-selectable integration
would load the model once at startup when its backend is configured and use
the grid by default. Keep slow inference off the session's async executor.

Install Playwright Chromium with `bunx playwright install chromium`, then run
`just relay-free smoke` from the root to test the local keyboard and mouse loop.
Set `CHROME_PATH` to a Chrome executable to use it for the test.
