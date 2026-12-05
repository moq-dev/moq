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
WebCodecs support.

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

`scene.rs` comes from the CPU grid prototype. The producer's renderer interface
lets another backend generate frames and indicate when it applied input while
the MoQ session, software encoder, and browser stay shared.

Install Playwright Chromium with `bunx playwright install chromium`, then run
`just relay-free smoke` from the root to test the local keyboard and mouse loop.
Set `CHROME_PATH` to a Chrome executable to use it for the test.
