# [M] Ride out transient session loss with buffered lookahead in moq-watch and @moq/watch

## Goal

Keep `rs/moq-watch` and `@moq/watch` draining already-buffered `lookahead` audio and video across transient session loss without suspending or silencing playback (keeping `Broadcast.out.status = "connecting"` in JS while buffered media drains), and resume from the current playhead without replaying already-heard media when the same broadcast identity returns.

Non-goals: keeping playback alive past an explicit disable, mute, `close()`, seek/mode switch, or a *new* broadcast identity; cutting off a normally finished broadcast before its buffered tail plays out; masking session loss with a second keepalive connection; public API or wire changes.

## Plan

Imported 2027-01-01 from [#15213](https://github.com/moq-dev/moq/issues/15213).

Decided 2027-01-01 (maintainer): uniform A/V lookahead drain with `status = "connecting"` and same-identity playhead resume in both Rust (`rs/moq-watch`) and JS (`@moq/watch`) in `0.22.0` (rejected: audio-only JS workaround; adding a new status variant; deferring to the `0.23.x`/`0.24` Rattle playout core).

### Root causes (verified on `main`)

1. **`@moq/watch` (`js/watch`)**:
   - When the session drops, `BroadcastReader.#runBroadcast` (`js/watch/src/broadcast.ts:862-867`) clears `out.active` and `#runStatus` (`js/watch/src/broadcast.ts:661-704`) sets `status = "connecting"`, while the buffered `lookahead` still sits encoded in `Container.Consumer` (`js/watch/src/audio/buffer.ts:41-42`).
   - `Audio.Decoder.#runDecoder` (`js/watch/src/audio/decoder.ts:828-873`) immediately calls `#retire()` (`:1484-1492`) -> `#stopActive()` (`:992-995`) whenever `active` disappears or closes, closing the `Container.Consumer` and dropping all encoded `lookahead`.
   - `Audio.Decoder.#idle` (`js/watch/src/audio/decoder.ts:415-419`) and `#runEnabled` (`:720-727`) suspend the `AudioContext` once config/ring looks idle.
   - When the same broadcast identity returns, `Audio.Decoder.#runDecoder` hits `else if (previous && phase.kind === "stopped") this.reset()` (`js/watch/src/audio/decoder.ts:868-873`), wiping the ring, and `#runSubscribeMaxDelay` (`:553-563`) joins `delay + lookahead` behind the newest frame, replaying already-heard audio from `0`.
   - `Video.Decoder.#runDecoder` (`js/watch/src/video/decoder.ts:537-568`) mirrors this by calling `deselect()`, `#clearCurrentFrame()`, and `#out.buffered.set([])` as soon as `broadcast.out.active` or `active` goes undefined.
2. **`rs/moq-watch`**:
   - `Player` already tracks `broadcast_identity` and `identity_generation` across transient reconnects (`rs/moq-watch/src/player.rs:273-276, 331-339`), and `AudioPlayback` already has a `resume` floor within a single `play_tracks` run (`rs/moq-watch/src/media.rs:549-595`).
   - However, `Media::play` (`rs/moq-watch/src/media.rs:105-153`) unconditionally executes `drop(playing.take())`, `self.presentation.reset(...)`, `self.playhead.clone().reset()`, and `video.pictures.clear()` whenever `following` emits a new `broadcast` handle, without checking whether `broadcast.info().identity` matches the identity already playing, and `play_broadcast`/`play_tracks` (`:157-305`) tears down on session loss rather than letting buffered audio and video drain while waiting for the same identity to return.

### Implementation steps

1. **Drain buffered media in container consumers before surfacing transport close:**
   - Audit `js/hang/src/container/consumer.ts` and `rs/moq-mux/src/container/consumer.rs` (note `rs/moq-mux/src/container/consumer.rs:124-126` already intends for buffered groups to drain before a track failure ends the reader): ensure a session/stream close allows already-buffered encoded groups/frames in the consumer to drain cleanly to the decoder before surfacing EOF/error, without blocking or leaking once drained.
2. **`@moq/watch` (`js/watch`):**
   - Distinguish transient session loss (`status === "connecting"` / route lost while following) from explicit disable, mute, `close()`, seek/mode change, a *new* broadcast identity, and a normal broadcast end (`#finished`).
   - Keep the active `Container.Consumer`, decoder pipeline, ring/video queue, and `AudioContext` alive (do not suspend via `#idle` or clear video frames/buffers) while buffered `lookahead` audio and video remain to drain during `"connecting"`, and preserve today's behavior on a normal broadcast end (`#finished`, `js/watch/src/broadcast.ts:1006-1008`) where the buffered tail plays out completely before transitioning offline.
   - Track the real broadcast `Identity` separately from `active.closed`: when a new handle returns with a **matching non-absent `Identity`**, keep the live playhead/clock and resume subscribing/handing over from the current playhead without resetting the ring or replaying already-heard media. On identity-less wires (`moq-lite-06`, `moq-transport`) where `active.identity` is `undefined`, never assume same generation; reset cleanly as today.
   - On explicit disable, mute, `close()`, seek/mode switch, or a different identity, tear down immediately with explicit terminal paths and zero leaked handles/tasks (`AGENTS.md`).
3. **`rs/moq-watch`:**
   - Carry the active `broadcast_identity` (`Option<moq_net::Identity>`) and current A/V playhead/resume state across transient session loss in `Media::play` (`rs/moq-watch/src/media.rs:105-153`), letting already-buffered audio and video drain smoothly while offline/reconnecting instead of dropping `playing` and resetting `presentation`/`playhead`/`video.pictures`.
   - When `following` yields a broadcast with a **matching `Some(identity)`**, hand over seamlessly from the current playhead without replaying already-heard audio/video or resetting the presentation clock. When `identity` is `None` (identity-less wires) or differs from the previous `Some(identity)`, keep the full reset and immediate cutover.
   - Preserve normal broadcast-end tail drain (`rs/moq-watch/src/media.rs:298`, letting buffered audio/video finish playing out before emitting `Offline { finished: true }`), while ensuring explicit stop, player drop, and identity change immediately cancel and release all spawned tasks, sinks, and decoder holds.
4. **Verification:**
   - Add deterministic unit/integration tests in both `js/watch` and `rs/moq-watch` covering:
     - Buffered `lookahead` audio and video draining seamlessly through 5 s, 10 s, and 12 s session losses (listen-only and publish+listen) with zero silence while buffer lasts and zero replayed audio on same-identity reconnect.
     - Buffer exhaustion during an outage longer than `lookahead` followed by same-identity reconnect resuming from the playhead/live edge cleanly without replay.
     - Repeated reconnects, identity-less wire fallback (`identity == None`/`undefined` resets rather than assuming same generation), normal broadcast end playing out its buffered tail to completion before going offline, and new broadcast identity cutover, seek/mode change, and explicit mute/disable/`close()` tearing down immediately without leaks.
   - Run `just js fast watch`, `just rs fast moq-watch`, `just test interop --all` if container consumer behavior changed across packages, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#15213](https://github.com/moq-dev/moq/issues/15213)

## Related

- [Build unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - future shared Rattle playout core should preserve transient-disconnect lookahead drain and same-identity resume
- [Rewrite moq-watch and moq-publish headless player/publisher cores in native Rattle](/quest/0.24/rattle-media/watch-and-publish-core.md) - future native Rattle watch core should preserve this contract
