# [M] End kixel-00-wip pushed tracks without a fixed 250 ms linger per hop

## Goal

Eliminate the fixed 250 ms `LINGER` wait per hop when ending a `kixel-00-wip` `Service::MoqPush` track by sending a final opened-group-stream count on the Publish Stream before `FIN`, using `RESET_STREAM_AT` header retention when `session.reliable_reset()` is true and explicit deduped per-reset group drop accounting on the Publish Stream when `!session.reliable_reset()`. Update `drafts/draft-lcurley-kixel.md` ("Ending a Push") in the same PR.

Non-goals: changing `moq-lite-07` or `moq-lite-08-wip` pull track-end semantics, changing `Service::Stream` or `Service::Moq`, or enabling `[kixel]` by default in `moq-relay` (owned by [lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14168](https://github.com/moq-dev/moq/issues/14168)):
- ✅ **Hybrid track-end design matching `moq-lite`:**
  1. Whenever `session.reliable_reset()` is true (raw QUIC / `kuic` and `qmux-02`), resetting a Publish Group Stream after its header is flushed and held uses `RESET_STREAM_AT` (`reset_at` / `writer.hold()` covering the header so `Publish ID` + `Group Start` always arrive reliably). For any reset whose header is held (or `held_acked()` on `Evicted` `STOP_SENDING`, matching `accounts()` in `rs/moq-net/src/lite/publisher/serve_group.rs:884-894`), the publisher sends **no** per-reset drop message on the Publish Stream: only a final message before `FIN` carrying the count of opened Publish Group Streams, so the receiver ends the track as soon as all opened groups have been accounted for and the 250 ms `LINGER` per hop is removed. Any opened group reset before its header is held (or evicted before `held_acked()`) still sends a drop message on the Publish Stream so flow-control-blocked resets cannot hang track end.
  2. When `!session.reliable_reset()` (e.g. WebTransport / H3, where `drafts/draft-lcurley-moq-lite.md:283-284` notes browsers may discard unread data on reset even if `RESET_STREAM_AT` was negotiated), the publisher ALSO names each reset group on the Publish Stream (deduped by group start, matching `moq-lite`'s `SUBSCRIBE_DROP` accounting) so a reset that discards an unread header cannot stall the receiver's count.
- ✅ **Update `drafts/draft-lcurley-kixel.md` ("Ending a Push") in the same implementation PR:** `kixel-00-wip` is unpublished, so wire changes are allowed in `0.22.x`.

Verified state on `main`:
- `Service::MoqPush` and the `LINGER = 250 ms` ingress wait (`rs/moq-net/src/link/push/ingress.rs`) currently live in draft PR [moq-dev/moq#14095](https://github.com/moq-dev/moq/pull/14095) (implementing [kixel-moq-push.md](/quest/0.22.x/kixel-moq-push.md)) and are not on `main` yet; `drafts/draft-lcurley-kixel.md` on `main` currently defines only the `0x30` service number and `Push`/`Listen` grants.
- `rs/moq-net/src/lite/publisher/subscribe.rs:1406-1408,1490` and `rs/moq-net/src/lite/publisher/serve_group.rs:570,884-894` already implement the `moq-lite` pattern: `reliable_reset: self.version.has_reliable_reset() && self.session.reliable_reset()`, calling `writer.hold()` once the group header is flushed so subsequent resets use `RESET_STREAM_AT`, and emitting control-stream drop accounting whenever `accounts()` is false (either `!reliable_reset`, or the stream was reset before `writer.held()`, or `Evicted` before `writer.held_acked()`).
- `drafts/draft-lcurley-moq-lite.md:283-284` documents why WebTransport cannot rely on `RESET_STREAM_AT` alone to deliver an unread `GROUP` header.

Implementation guidance:
- **Wire & draft (`drafts/draft-lcurley-kixel.md`)**: update the "Ending a Push" section of `Service::MoqPush` to specify:
  - A final message sent on the Publish Stream before `FIN` carrying the total count of Publish Group Streams opened under that `Publish ID`.
  - `RESET_STREAM_AT` header retention covering `Publish ID` + `Group Start` whenever the transport guarantees reliable reset delivery (`session.reliable_reset()`).
  - Per-reset drop messages on the Publish Stream (deduped by group start) whenever `!session.reliable_reset()` or an opened Publish Group Stream is reset before its header is held (or evicted before the header is acknowledged), and the receiver rule for counting each unique group start once across arrived Publish Group Streams and Publish Stream drop notices so the track ends as soon as the final count is reached (even if a group both arrived and was reported dropped).
- **Publisher / egress (`rs/moq-net`)**:
  - Hold the Publish Group Stream header with `RESET_STREAM_AT` (`writer.hold()` / `reset_at`) once flushed whenever `session.reliable_reset()` is true.
  - Whenever `!session.reliable_reset()`, or an opened group stream fails before `writer.held()` (or is evicted before `writer.held_acked()`), report its group start on the Publish Stream (deduped by group start).
  - Before sending `FIN` on the Publish Stream, send the final message carrying the count of opened Publish Group Streams.
- **Receiver / ingress (`rs/moq-net`)**:
  - Track accounted group starts (deduped across opened Publish Group Streams and Publish Stream drop messages) against the final count received before `FIN`.
  - End the track immediately once the final count is reached (and bound tracked state cleanly on malformed counts or stream close), removing the fixed 250 ms `LINGER` timer.
- **Verification**:
  - Add unit and multi-hop relay integration tests covering both `session.reliable_reset() == true` (zero per-reset drop messages once the header is held, drop message sent when reset before the header is held or evicted before `held_acked()`, immediate track end after last group) and `session.reliable_reset() == false` (reset before header read accounted via Publish Stream drop message, duplicate arrival + drop deduped, no stall), plus a multi-hop timing check confirming track end no longer pays 250 ms per hop.
  - Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: none. Wire: `kixel-00-wip` `Service::MoqPush` Publish Stream final opened-group count message and `!reliable_reset()` per-reset drop message (unpublished `-wip` wire).

## Required

- [Add N:1 anycast Service::MoqPush (LISTEN/PUBLISH) to kixel-00-wip, moq-net, and opt-in moq-relay](/quest/0.22.x/kixel-moq-push.md) - introduces `Service::MoqPush` and the `LINGER = 250 ms` ingress wait (currently in draft PR #14095)

## Closes

- [#14168](https://github.com/moq-dev/moq/issues/14168)

## Related

- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - should land before `[kixel]` turns on by default
