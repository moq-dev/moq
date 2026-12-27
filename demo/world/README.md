# World model demo

Steer an interactive world model from a browser over MoQ. One producer renders
a shared world and publishes it to a relay. Viewers watch it through the relay,
and any of them can move the camera by publishing a **control** track back.

```text
world model ──world.hang──▶ relay ──world.hang──▶ viewers
            ◀──viewer/world/{viewerId}── relay ◀── the viewers that steer
```

The reference producer, [`rs/moq-world`](../../rs/moq-world), raycasts a small
scene on the CPU. Any other world model works the same way by publishing the
[tracks below](#tracks), with no plugin or side channel; see
[Bring your own model](#bring-your-own-model).

## Running locally

```bash
just world                                  # relay + reference world + web player
just world producer https://cdn.moq.dev/demo  # only the world, against another relay
just world web https://cdn.moq.dev/demo       # only the player
just world smoke                            # steer a real world from headless Chromium
```

Click the picture, then move with WASD and look with the arrow keys or by
dragging. The panel beneath splits the time from your input to the canvas.

The page takes its settings from the URL, and the `<moq-world>` element
(`@moq/demo-world/element`) from attributes:

| Query | Attribute | Default | |
| --- | --- | --- | --- |
| `url` | `url` | `http://localhost:4443` (page only) | relay to connect to |
| `broadcast` | `broadcast` | `world.hang` | path of the world |
| `viewerPrefix` | `viewer-prefix` | `viewer/world` | prefix to publish controls beneath |
| `singleViewer` | `single-viewer` | off | trust the [marker in the picture](#marker-in-the-picture) |

To host several worlds on one relay, give each producer and its players their
own pair, such as `world/gpu1.hang` with `viewer/world/gpu1`.

## Tracks

```text
world.hang                   <- the world, shared by every viewer
  catalog, video                hang catalog and H.264
  frame-timing                  JSON Snapshot, optional

viewer/world/{viewerId}      <- one per viewer that steers
  control                       JSON Snapshot
```

Both JSON tracks are [`moq-json`](../../rs/moq-json) snapshots without deltas,
timestamped in microseconds.

### Video

A `hang` catalog with one video rendition, played at `delay: "instant"`. Stop
rendering while the track has no subscribers, and start a new group with a
keyframe on resume.

### `control` (viewer to world model)

```json
{ "sequence": 42, "keys": ["KeyW", "ArrowLeft"], "pointer": [120, -35] }
```

| Field | |
| --- | --- |
| `sequence` | counts this viewer's snapshots, in 32 bits |
| `keys` | the `KeyboardEvent.code` of each key held: `KeyW`, `KeyA`, `KeyS`, `KeyD`, or an arrow; ignore any other |
| `pointer` | total drag in pixels, right and down, since this broadcast began |

- `pointer` accumulates, so skipping a snapshot loses no movement. Take the
  first snapshot you receive as the baseline and apply only later differences.
  The player starts every broadcast at `[0, 0]` and sends that before any drag.
- A player publishes once its viewer focuses the picture. It stops after 60
  seconds without input or a held key, and picks a new id next time. Passive
  viewers publish nothing.
- Release a viewer's keys when its broadcast goes away.
- Only a direct child of the prefix is a viewer. `viewer/world/gpu1/abc`
  belongs to the world at `viewer/world/gpu1`, not the one at `viewer/world`.

Viewers are untrusted. The reference producer reads at most 16 at once, with
the rest waiting for a slot, and ignores ids over 64 bytes and snapshots over
1024 bytes.

### `frame-timing` (world model to viewers)

```json
{ "frames": [{ "viewer": "k3x9qa", "sequence": 42, "timestampUs": 8120000,
    "waitMs": 11.2, "sceneMs": 4.1, "encodeMs": 1.3, "producerRttMs": 8.0 }],
  "video": { "width": 320, "height": 180, "targetFps": 25, "generatedFps": 25.0 } }
```

Each entry says that the frame at `timestampUs` applied one viewer's input.
`viewer` is the path segment beneath the prefix exactly as announced, and
`sequence` is copied from its `control`. Every viewer counts for itself, so
two may send the same number: a player reads only the entries naming it.

| Field | |
| --- | --- |
| `waitMs` | from receiving the input to starting the frame |
| `sceneMs` | generating the picture |
| `encodeMs` | encoding and publishing it |
| `producerRttMs` | round trip between the producer and its relay, if known |
| `generatedFps` | measured frame rate, or `null` until known |

Repeat an entry in the next few snapshots, since a player may skip one, and
report an input on several frames, since a player may skip the first. The
reference producer uses eight of each.

The track is optional. Without it, the player still shows the video, its own
decode and render times, and its relay round trip.

### Marker in the picture

A producer without `frame-timing` can draw the last applied `sequence` into the
top left 102×12 pixels: 34 cells of 6×6 in two rows of 17. The first is white,
the second black, and the other 32 hold the bits, lowest first, white for one.

The marker cannot say whose sequence it is, so it only works with one viewer.
A player ignores it unless you set `single-viewer` and the world has no
`frame-timing`. The reference producer draws it only while one viewer steers.

## Bring your own model

[`world_model.py`](../../py/moq-rs/examples/world_model.py) connects a Python
model straight to the relay with the [`moq`](../../py/moq-rs) package, which
encodes on the GPU where it can. Its `step` function takes the controls and
the time since the last frame, and returns RGBA pixels: call your model there.

```bash
python py/moq-rs/examples/world_model.py --url http://localhost:4443
```

Run `just relay` and `just world web` beside it to steer it.
