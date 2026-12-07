# [L] Players cut an unfinished audio track

## Goal

Watch (`js/watch`) and native playback (`rs/moq-cli`, over `rs/moq-audio` and
`rs/libmoq`) implement the hang draft's
[rendition withdrawal](/drafts/draft-lcurley-moq-hang.md#audio-withdrawal)
section, so an agent's barge-in stops the interrupted speech. A track's own
end decides what a player does with the audio it queued: a clean finish drains
it, and a track that ends unfinished cuts it without failing the player.

Watch's shared-ring ownership becomes an explicit, pure state machine with an
exhaustive transition test, replacing the implicit ownership whose edge cases
kept eight review rounds of
[moq-dev/moq#10827](https://github.com/moq-dev/moq/pull/10827) from converging.

## Plan

Decided 2026-12-06 and 2026-12-07 (maintainer, on
[moq-dev/moq#10827](https://github.com/moq-dev/moq/pull/10827)):

- ✅ The track's own end decides: `None` is a clean finish and drains, and
  `Err` means the track ended unfinished and cuts it without failing the
  player. No public lifecycle query is added (rejected: drafted
  `track_lost()`/`track_finishing()`/`lost()`/`finishing()` queries, a typed
  `end()`, finishing the track at the cut).
  [Decision](https://github.com/moq-dev/moq/pull/10827#issuecomment-7468729059)
- ✅ Disabling a rendition cuts its queued audio at once in both players, even
  a cleanly finished tail, keeping only audio up to an explicit media end.
  Only catalog removal drains (rejected: moq-cli drains a finished tail too).
  [Decision](https://github.com/moq-dev/moq/pull/10827#issuecomment-7473281532)
- ✅ Removing a rendition from the catalog cuts nothing by itself: the player
  reads its track until the track ends, even when the same update names a
  replacement.
  [Decision](https://github.com/moq-dev/moq/pull/10827#issuecomment-7470886438)
- ✅ Pointing a rendition ID at another track is a seamless switch in both
  players: the old track's audio plays until the new track's first frame
  (rejected: treat remap as withdrawal).
  [Decision](https://github.com/moq-dev/moq/pull/10827#issuecomment-7466467392)
- ✅ A clean finish across an audio format change overlaps two Watch graphs:
  the outgoing graph plays its tail while the successor starts on its own
  (rejected: defer the rebuild to the declared end).
  [Decision](https://github.com/moq-dev/moq/pull/10827#issuecomment-7466467392)
- ✅ A rendition removed and restored under the same ID keeps its reader until
  the playback identity resolves, then compares it.
  [Decision](https://github.com/moq-dev/moq/pull/10827#issuecomment-7473281532)

Decided 2026-12-07 (maintainer, after `/quest-advice` from Claude Fable 5.2
and Gemini 4 Neon, which agreed):
[Decision](https://github.com/moq-dev/moq/pull/10827#issuecomment-7474152070)

- ✅ Split the player change out of the spec PR and redesign Watch's ring
  ownership (rejected: another local patch on the existing shape).

Starting point: port the player paths at
[c9f9943915](https://github.com/moq-dev/moq/commit/c9f9943915eae2d377c27f2ff871eebac45b7996),
kept on the `archive/player-unfinished-audio` branch (`js/watch/src/audio`,
`rs/moq-cli/src/play/media.rs`, `rs/moq-audio/src/decode/consumer.rs`,
`rs/libmoq/src/audio.rs`), onto `main`, which has moved since (for example
`moq-audio`'s decoders). Its tests (371 Watch audio tests and 330 moq-cli tests
under `just rs test -p moq-cli --features play` at that head) are the safety
net; keep them passing, rewriting a test only where it pinned the old
internals. That head also makes `moq_audio::decode::Consumer::read` count a
packet the codec refuses in `Stats::errors` and report it as `Read::Gap`, so
every `Err` it returns is terminal. That is patch-safe: a caller that logged a
per-packet error and kept reading still works and sees a gap instead, so note
it in the changelog with no `MIGRATE.md` entry. It reaches the FFI and libmoq
readers too.

Watch design:

- Replace `Handover` (`js/watch/src/audio/handover.ts`), `AudioBuffer`'s
  `#declared`, and the decoder's `#discardUnfinished` with one pure module
  that owns the shared ring's state, with no signals, timers, or I/O:
  - `RingState`: `empty` | `owned` | `bridging` | `draining`. `owned` names
    the attempt whose audio the ring holds and any end it declared; `bridging`
    holds a predecessor's tail while a successor attempt has not yet placed its
    first frame; `draining` plays a declared end out after its writer closed.
    Each variant carries what its transitions need, so a disable, cut, or
    drain is computed from the state alone: the owning attempt, each end as
    `{ at, cause: "media" | "finish" }` (a disable keeps queued audio only up
    to a media end), and in `bridging` both the predecessor (its attempt and
    end) and the successor's lease, so the predecessor can still finish or end
    unfinished while bridging.
  - A per-attempt `Writer` lease: `{ kind: "pending", end? }` |
    `{ kind: "placed" }` | `{ kind: "closed" }`. A pending successor's end
    stays on its own lease, never on the ring, until its first frame places
    it.
  - Model the graph each attempt plays on: a successor of another sample rate
    or channel count gets its own graph while the predecessor's committed
    tail plays out on the retained one, so the machine tracks which attempt
    each graph holds and `close graph` names the graph it closes.
  - Transitions are functions of `(state, event) -> (state, effects)` where
    effects are explicit (`cut`, `truncate(at)`, `drain(end)`, `close graph`).
- Separate attempt cuts (one subscription ended unfinished, was disabled, or
  aborted during admission) from player-level resets (broadcast replaced or
  disabled, decoder closed). An attempt cut touches only what its own lease
  placed; a player-level reset clears every state.
- Fold the running phase's side-booleans (`retiring`, `buffered`, and the
  `Delivery.drained` signal) into one phase union.
- Add an exhaustive transition test that enumerates every reachable sequence
  of events up to a bounded depth over the state machine, asserting the
  invariants: a cut never removes audio or closes a graph another attempt
  placed, a successor never overwrites its predecessor's declared end, and
  every state reaches `empty` or `draining` once all writers close. Include
  cross-shape successors in the enumerated events. This is the independent
  second verification beside the decoder tests.

moq-cli: keep its structure (`Retirement`, per-rendition sinks); add a
comment stating the shared rule (track end decides, disable cuts, removal
drains, remap switches) and pointing at the hang draft section. Fix, with the
smallest change that keeps that structure, one gap in the starting point: once
`play_audio` returns a cleanly finished tail, `play_broadcast` drains its sink
in a detached `tails` task that a later disable of that rendition never
reaches, so up to the sink's buffered depth keeps playing after the disable
that the maintainer decided cuts it. Add a test for it.

Regression tests (each fails on c9f9943915 or on the first naive port):

- The round-3 Codex repro: live `play`, `play(12)`, read a quantum,
  `finishTrack()`, wait for `ring.end`, `successor()`, then
  `renditions({ "audio-2": { track: "audio-2", enabled: false } })`. Expect
  `resets() === 0`: the finished tail belongs to the removed predecessor and
  drains, while the disabled successor is cut (1 on c9f9943915).
- A pending successor's declared end never overwrites its predecessor's end
  on the ring.
- An attempt cut on a successor that changed shape never closes the
  predecessor's committed cross-shape tail on the retained graph.

Verification: all `js/watch/src/audio` tests, `just rs test -p moq-cli
--features play`, `just check`, Chromium media tests (rendition rename,
disable and re-enable, live replacement, a real listen across a format
change), and `just test interop --all` (the change touches libmoq's read
loop).

Public API: behavior only, no new API. Wire: none (implements an existing
draft section).

## Waiting

- moq-dev/moq: [moq-dev/moq#10827](https://github.com/moq-dev/moq/pull/10827)
  lands the hang draft's `{#audio-withdrawal}` section this quest implements.
  Check it merged into `main` (`grep -n audio-withdrawal
  drafts/draft-lcurley-moq-hang.md`), then delete this item.

## Related

- [Implement the moq-agent Rust crate](/quest/m3/agent/rust.md) - publishes
  the barge-in withdrawal this plays
- [moq-dev/moq#10940](https://github.com/moq-dev/moq/issues/10940) - moq-gst
  still plays an unfinished track's queued tail
