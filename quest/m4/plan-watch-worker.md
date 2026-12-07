# [L] Plan: where the watch worker lives and who spawns it

## Goal

A measured decision on how `@moq/watch` moves its heavy lifting off the main
thread, recorded by rewriting [Watch worker](/quest/m4/watch-worker.md). The
jank harness and the N-player sweep that decided it land and run nightly; the
prototypes themselves are discarded.

The outcome being chased is jank immunity: a long main-thread task (app JS,
layout, a React commit) never stalls or drops video and never underruns audio.

Boundaries: watch only. Publish and encode stay where they are, but the chosen
shape must let a later publish handle share the worker's connection, so room
keeps one session for publishing and watching.

## Plan

Moved from the lab (m9) to m4 2026-11-13 (maintainer, /quest-plan):
[watch-worker](/quest/m4/watch-worker.md) in m4 requires it, and no quest
requires one in a later milestone. ✅ m4, beside its only consumer, which
waits for the cut too (rejected: m3, planning ahead of a consumer that cannot
start; moving watch-worker and watch-decode-gate to the lab).

Prototype both models on the same pipeline and measure them against each other:

- **Invisible worker, backend handles.** One lazily created worker per page
  owns every connection (a worker-side pool, like today's per-page pool), the
  subscription, container parsing, both decoders, `Sync`, and an
  `OffscreenCanvas` per player. Main-thread objects are thin handles whose
  signals only cross the boundary on demand: nothing is posted until a main
  subscriber or effect reads a signal, and posting stops when the last one
  leaves. This is the preferred ergonomics, since most applications will never
  spawn a worker themselves.
- **Application-spawned workers.** The composable classes (`Video.Decoder`,
  `Renderer`, `Sync`, `Audio.Decoder`) become DOM-free and run in any worker
  the application creates; `Player` is one such composition with a bundled
  worker. Rendering, decoding and pacing are then shared code, and only the
  spawning differs.

Settled constraints either way:

- `AudioContext` and the render worklet stay on main. The worklet's ring
  endpoint is handed to the worker so decoded PCM never transits main, and
  the playhead reaches `Sync` the same way. Main creates a `MessageChannel`
  and transfers one port to the worker and the other to the worklet (over
  `node.port`); PCM and playhead state then flow worker to worklet and back on
  that channel. This keeps playback immune to main-thread jank without
  COOP/COEP. A transferred `ReadableStream` is not an alternative: it is
  postMessage underneath, and the worklet would still drain it into its ring.
- `Sync` lives in the worker. Main-thread readers (captions, UI) observe it
  through the bridge.
- `IntersectionObserver`, `visibilitychange`, and the element's size stay on
  main and reach the worker as inputs. A canvas can be transferred only once,
  so a replaced canvas element is a new transfer.
- `RendererOutput` already exposes a timestamp in place of the frame.
  `Player`'s paused-poster gate still reads the renderer's internal
  `painted` frame. Move the gate with the renderer or send a painted flag
  across the bridge. Timestamps and stats cross the bridge like any other
  signal.
- The cross-thread signal bridge is a generic addition to `@moq/signals`, not
  private to watch. Prove its shape here.

The harness drives a real browser, injects main-thread busy loops of varying
length during playback, and counts stalled or dropped video frames, audio
underruns, and A/V skew. Use audible output as the audio reference. The
worklet reports the render position, whereas `AudioContext.getOutputTimestamp()`,
which the current buffer reads on main, estimates the output-device position.
Prove the worker can keep sync while the main thread cannot refresh that
estimate. The sweep runs N players over one relay and records CPU, memory,
and delivery against N, per the fan-out rule. Extend `bench/browser`
(`just bench-browser`, see `bench/README.md`) and its artifact conventions
instead of starting another harness.

The rewritten implementation quest names the chosen model, the public handle
shape of `Player` and `<moq-watch>`, what happens to the composable classes,
the worker bundling (the publish capture worker's `?worklet` import in
`js/publish/src/video/processor.ts` is the precedent: a lazy blob plus a
hostable file under the package's `assets()` base), and the follow-up
quest for moving publish onto the same worker if the handle model wins. That
follow-up wires the capture worklet to the encoder worker with a
`MessageChannel` too, so captured PCM also skips main.

## Waiting

- Maintainer (action): run a dedicated `/quest-plan` session to pick the worker ownership model (invisible worker vs application-spawned workers) or confirm the prototyping scope before starting (verify: model choice or concrete implementation plan is recorded and this wait is deleted).

## Related

- [Watch worker](/quest/m4/watch-worker.md) - the implementation this rewrites
- [Watch sync across broadcasts](/quest/0.23.0/watch-sync-broadcasts.md) - preserve the shared `Timeline` its players link to when they move off main
