# [XL] A preempted group pauses and continues in lite-08, by reset or by takeover

## Goal

In `lite-08`, if [group-takeover-measure](/quest/m4/group-takeover-measure.md) shows drop + bounded `SUBSCRIBE` is insufficient, a group that loses its stream to a higher-priority one pauses instead of dropping and continues on a later stream: either the publisher resets the lowest-priority Group Stream to free credit, or (when every sent byte on that stream is acknowledged and parked between frames) the new higher-priority group (from any subscription on the session) takes over the stream with an in-band marker and zero credit wait. Older versions keep resets as final drops.

## Plan

Decided 2026-11-16 (maintainer, `/quest-plan` of pre-cut audit): ✅ paused groups and continuations left `lite-07` ([moq-dev/moq#8965](https://github.com/moq-dev/moq/pull/8965)) to be redesigned together with takeover as one `lite-08` feature (history from the earlier `lite-07-wip` implementation lives in [moq-dev/moq#8545](https://github.com/moq-dev/moq/pull/8545), [moq-dev/moq#8673](https://github.com/moq-dev/moq/pull/8673), and [moq-dev/moq#8843](https://github.com/moq-dev/moq/pull/8843); `lite-07` froze `GROUP_END` (`Payload Length == 0`) to mean "group is whole + exclusive end delta" and deleted wire `FETCH`).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split the "Measure first" kill-switch into [group-takeover-measure](/quest/m4/group-takeover-measure.md), add [fetch-preempted-group](/quest/m3/fetch-preempted-group.md) to `## Required`, prune the superseded Nov 2026 `lite-07-wip` bullets (which reused `GROUP_END` for pause and referenced deleted Fetch Streams), and keep this quest gated behind a `/quest-plan` wire-design session once measurement justifies it.

Settled principles carried forward:
- Only take over a stream whose writer is parked between frames and whose sent bytes are fully acknowledged (`stream.acknowledged()`; fall back to reset if mid-frame or unprovable, as in browsers without send-stream stats).
- The taking-over `GROUP` may belong to any subscription on the session (`GroupRecv` rebinds at each `GROUP` message).

Open `lite-08` wire questions to settle in `/quest-plan` (after [group-takeover-measure](/quest/m4/group-takeover-measure.md)):
1. **Pause/takeover marker encoding:** `lite-07` froze `GROUP_END` on `Payload Length == 0`; define a distinct `lite-08` marker (e.g. `GROUP_PAUSE`) without conflicting with `GROUP_END`.
2. **Pause signal without reset error codes:** browsers lose reset codes after stream data, so signal pause on the Subscribe Stream or via the in-band marker identically in Rust and JS.
3. **Continuation start position:** decide how a continuation avoids resending already-received frames (starting at the reader's position vs the stream's last frame).
4. **IETF object-record tracks:** define whether tracks carrying `ietf` extension object records can pause/take over or stay reset-only.

Implementation scope (once settled):
- Update `drafts/draft-lcurley-moq-lite.md` (`moq-lite-08-wip`), `rs/moq-net`/`rs/moq-wire` (`transport::open::Lines` handoff + multi-group `GroupRecv`), and `js/net` (`OpenStream` + multi-group reader).
- Extend the `kla` subscription checks from [retire-subscribe-tla](/quest/m3/formal-invariants/retire-subscribe-tla.md) for pause, continuation, and cross-subscription takeover, plus browser/WebTransport multi-track credit tests (`test/stream-credit`). Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: additive pause/yield error or status in Rust and `@moq/net` (TBD in `/quest-plan`). Wire: `lite-08` paused groups, continuations, takeover marker, and multi-group streams (wire phase).

## Waiting

- Maintainer (action): once [group-takeover-measure](/quest/m4/group-takeover-measure.md) reports its baseline numbers, either delete this quest or run a `/quest-plan` session to settle the four `lite-08` wire questions above and open `phase = "wire"` (verify: Plan records the settled wire design or the quest is deleted).

## Required

- [A reader fetches a group reset to make room](/quest/m3/fetch-preempted-group.md) - `lite-07` recovery baseline
- [Measure group preemption cost](/quest/m4/group-takeover-measure.md) - kill-switch measurement deciding whether `lite-08` takeover is worth building
