# [M] Accept 0.22.0-0.22.4 one-tick boundary overlap on receive

## Goal

Live `moq-lite-07` viewers and relays running current Rust (`rs/moq-net`) and JS (`js/net`) accept the one-tick group-boundary overlap written by `moq-cli` 0.22.0-0.22.4 publishers instead of dropping every second group, via a clearly marked temporary receive-side migration shim scheduled for deletion in `0.23`, while local producers stay strict. Also diagnose and handle the one `bbb` group that still hit `TimestampMismatch` after 46 frames during triage testing so every genuine 0.22.0-0.22.4 end-marker pattern works without masking real timestamp regressions.

Non-goals: wire format changes, public API changes, loosening local producer span enforcement, or changing `moq-mux` or legacy Hang producer output.

## Plan

Decided 2026-12-23 (maintainer, `/quest-import` on [moq-dev/moq#13439](https://github.com/moq-dev/moq/issues/13439), overriding [moq-dev/moq#11602](https://github.com/moq-dev/moq/pull/11602)'s strict-receive rejection): ✅ accept the one-tick boundary overlap on receive as a clearly marked temporary migration shim (marked for deletion in `0.23` per `AGENTS.md`) in both Rust (`rs/moq-net`) and JS (`js/net`), while keeping local producers strict (rejected: keeping strict receive rejection and forcing immediate publisher upgrades; relaxing local producers too).

### Root cause on `origin/main`

Culprit: [moq-dev/moq#11602](https://github.com/moq-dev/moq/pull/11602) (`fix(net)!: enforce group spans and carry timed ends across moq-transport`, shipped in `@moq/net` 0.22.2 and `moq-relay` 0.22.4).

1. `moq-cli` 0.22.0-0.22.4 (pre-`#11602` `rs/moq-mux/src/container/producer.rs`) closed each video group by appending an extra empty duration/end-marker frame stamped at the next group's start timestamp `t_next`, rather than ending the group via `finish_at` / `GROUP_END`.
2. In Rust (`rs/moq-net/src/model/track/spans.rs:95-125,180-200`, called from `rs/moq-net/src/model/group.rs:2235-2269,2986-3005,3296-3315`):
   - Writing that end-marker frame at `t_next` in group `G_n` raises `span.next` to `t_next.saturating_add(1)` (`spans.rs:122`).
   - When `G_{n+1}` arrives at `key = t_next` with frame 0 at `t_next`, `Neighbors::admit` (`spans.rs:180-188`) sees `floor = t_next + 1` and rejects `start < floor` with `StreamError::TimestampMismatch`.
   - If `G_{n+1}` arrives before `G_n`'s end-marker frame, `Spans::frame` (`spans.rs:118-120`) and `Neighbors::frame` (`spans.rs:192-197`) see `ceiling = t_next` and reject `timestamp >= ceiling` with `TimestampMismatch`.
   - Dropping `G_{n+1}` leaves no span bound at `t_next`, so `G_{n+2}` fits past `t_next + 1` and succeeds, then its end-marker drops `G_{n+3}`, losing every second group (~2 s freezes every 4-6 s). A relay running `moq-relay` 0.22.4+ enforces the same check on ingest and drops those groups for viewers on every version.
3. In JS (`js/net/src/track.ts:3895-3947,4110-4119` and `js/net/src/group.ts:959-971`):
   - Each received frame calls `span.reach(at + 1n)` (`js/net/src/group.ts:970`), extending `span.next` to `t_next + 1n` (`js/net/src/track.ts:3941-3946`).
   - `#admitStart` (`js/net/src/track.ts:3912-3918`) then rejects `G_{n+1}`'s start `t_next < t_next + 1n` with `TimestampMismatch`, and out-of-order arrival hits `next > ceiling` in `reach` (`js/net/src/track.ts:4116-4118`).

### Approach

- **Investigate the `bbb` 46-frame failure first**: inspect `bbb` on `https://cdn.moq.pro/demo` (or reproduce with `moq-cli` 0.22.0-0.22.4) to determine why one `bbb` group still hit `TimestampMismatch` after 46 frames during triage testing (for example, out-of-order arrival hitting the `ceiling` check on the trailing frame, a trailing frame shape differing from an empty marker, or rounding/cadence behavior in 0.22.0-0.22.4). Make sure the receive shim covers every genuine 0.22.0-0.22.4 end-marker pattern cleanly without masking real timestamp regressions.
- **Rust receive-side migration shim (`rs/moq-net`)**:
  - Keep local producers (`append_group`, `create_group`, local `write_frame`/`write_batch`/`create_frame`, `finish_at`) strictly enforcing `#11602`'s non-overlap rule (`frame < next_start`, `start >= prev_frame + 1`).
  - On the receive path (wire-fed/received groups created via `create_group_at` / `fill_group_at` in `rs/moq-net/src/lite/subscriber.rs:321-330` and checked in `rs/moq-net/src/model/group.rs` and `rs/moq-net/src/model/track/spans.rs`), accept the one-tick boundary overlap emitted by 0.22.0-0.22.4 publishers in both arrival orders (lower group's trailing frame arriving before `G_{n+1}`'s frame 0, and `G_{n+1}`'s frame 0 arriving before the lower group's trailing frame), while still rejecting real overlaps (frames strictly past `next_start`, a group starting strictly inside a lower group's span or declared `GROUP_END`, or decreasing timestamps within a group).
  - Verify relay cache, time-anchor lookups, `GROUP_END` handling, and downstream forwarding (`moq-lite-07`, `moq-lite-06`, `moq-transport`) remain sound when a relayed group carries that boundary frame.
  - Update `rs/moq-net/src/model/spans_model.rs` so the exhaustive `klaw` model continues proving strict non-overlap for local producer ops (`Op::Append`, `Op::Create`) while accurately checking the temporary receive-side exception for `Op::Receive`.
- **JS receive-side migration shim (`js/net`)**:
  - Mirror the exact same receive-only one-tick boundary exception in `js/net/src/track.ts` (`#admitStart`, `#neighbors`, `spanGroup` / `reach`, `#extend`) and `js/net/src/group.ts` for wire-fed/received groups (`#wire` / `hooks.receiveGroup`), keeping local producers (`appendGroup`, `createGroup`, `writeFrame`, `finishAt`) strict.
- **Migration marker and release rollout**:
  - Mark the shim clearly in both Rust and JS with `TEMPORARY MIGRATION` comments noting deletion in `0.23` per `AGENTS.md`.
  - Note `release` backport candidacy once landed on `main` so `moq-relay` and `@moq/net` 0.22.x patch releases stop dropping groups from 0.22.0-0.22.4 publishers.

### Verification

- **Rust unit tests (`rs/moq-net`)**:
  - Received groups with a one-tick boundary frame at `next_start` succeed in both arrival orders (in-order and out-of-order), directly and through a relay hop.
  - Regression test for the exact `bbb` 46-frame failure pattern uncovered during investigation.
  - Strict rejection still holds for local producers (`append_group`, `create_group`) and for genuine receive violations (frame strictly past `next_start`, group start strictly inside a lower group's span, or decreasing timestamps within a group).
  - Updated `klaw` model tests in `rs/moq-net/src/model/spans_model.rs` pass.
- **JS unit tests (`js/net`)**:
  - Mirror the received-vs-local and arrival-order cases in `js/net/src/track.test.ts` and `js/net/src/lite/subscriber.test.ts`.
- **Wire-compat regression (`just test wire-compat`)**:
  - Add a multi-group released-publisher (`0.22.0`-`0.22.4`) regression case to `test/interop/compat.sh` / `test/interop/interop.sh` exercising a released `moq-cli` publisher sending multiple video groups over `moq-lite-07` to current Rust and JS subscribers (directly and through current `moq-relay`), asserting zero dropped groups.
- **Live-surface check**: if `https://cdn.moq.pro/demo` still runs a 0.22.0-0.22.4 publisher, verify `boy/big2small.hang` and `bbb` play over `moq-lite-07` with zero group-sized pauses.

Public API: none. Wire: none.

## Closes

- [#13439](https://github.com/moq-dev/moq/issues/13439)

## Related

- [moq-dev/moq#11602](https://github.com/moq-dev/moq/pull/11602) - introduced strict group-span enforcement on local producers and receive
- [Fix live-join Delay defaults and superseded join-group startup buffering](/quest/0.22.0/live-join-delay-defaults.md) - separate live-join boundary issue (`#13269`) referenced in `#13439`
