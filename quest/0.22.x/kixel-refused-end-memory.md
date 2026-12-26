# [S] Remember ends that recently refused a Kixel dial with NO_CAPACITY

## Goal

`Switch` (`rs/kixel-net/src/stream/switch.rs`) ranks ends that recently refused a dial with `RefuseCode::NO_CAPACITY` behind unmarked ends during `Loads::pick`, avoiding repeated wasted round trips and `MAX_TRIES` exhaustion against a full end filled by another relay while never permanently starving an end once it has capacity again.

Non-goals: excluding marked ends altogether (a marked end must still be tried when no unmarked end is available); changing wire format or public API (`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes).

## Plan

[PR #14068](https://github.com/moq-dev/moq/pull/14068) landed per-switch in-flight tunnel load balancing in `rs/kixel-net/src/stream/switch.rs` (`MAX_TRIES = 16` at `:243`, `Retry::next` at `:270-280`, `Loads::pick` at `:332-340`). When relay `x` fills end `A`, relay `y` has zero open tunnels to `A` and keeps picking `A` first on every unnamed dial until `A` refuses with `NO_CAPACITY`.

Decided 2026-12-25 (maintainer): ✅ clear an end's "full" mark when a tunnel from this switch to that end closes, accepts, or changes its claim, plus a short expiry on an injected clock with a justified duration; bound marks to currently claimed ends and rank marked ends last rather than excluding them (rejected: accept/claim-change only without expiry).

### Implementation

1. **Track per-end `NO_CAPACITY` marks in `Switch` / `Loads` (`rs/kixel-net/src/stream/switch.rs`)**:
   - Record an end's identity with a timestamp from an injected clock (`kio::clock::now()`) when a dial to it is refused with `RefuseCode::NO_CAPACITY` (`refuse` at `:236` / `Retry::next` at `:267-293`).
   - Clear the mark for that end when:
     - a tunnel from this switch to that end accepts,
     - an accepted tunnel from this switch to that end closes (do not clear in `Loaded::drop` at `:349-358` for an unaccepted or refused dial attempt: `Retry::next` at `:281-283` replaces `replay`/`send`'s `Load` immediately on `NO_CAPACITY`, which would wipe the mark set by the same refusal; track accepted state on `Load` or clear only on accepted-tunnel close),
     - that end's claim changes or is withdrawn (also pruning any mark whose end is no longer claimed, bounding stored marks to the set of currently claimed ends), or
     - a short expiry elapses on the injected clock (document the chosen duration's justification in code).
2. **Rank marked ends last in `Loads::pick` (`rs/kixel-net/src/stream/switch.rs:332-340`)**:
   - Partition or prefer unmarked candidates over currently marked candidates (still applying power-of-two-choices by in-flight tunnel count within the preferred tier), falling back to marked candidates when every remaining candidate is marked so no end is ever excluded when it is the only option.
3. **Tests (`rs/kixel-net`)**:
   - Use the injected/mocked clock (no host-clock sleeps) to verify:
     - after end `A` refuses `NO_CAPACITY`, subsequent dials go to unmarked end `B` first without an extra refused round trip;
     - in a pool with >`MAX_TRIES` full ends plus one end with room, dials reach the end with room instead of exhausting `MAX_TRIES`;
     - when every end is marked full, dials still try marked ends rather than failing immediately;
     - an end's mark stays set when the refused attempt's `Load` drops during `Retry::next`, and clears on tunnel accept, accepted-tunnel close, claim change/withdrawal (with no leaked entries for withdrawn ends), and short clock expiry.
   - Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Closes

- [#14081](https://github.com/moq-dev/moq/issues/14081)
