# [S] Fix lite-07 routing and claim-accounting bugs in moq-net and kixel-net

## Goal

Fix `lite-07` grant-clamped `Above` segment counting, pre-`ANNOUNCE_OK` and duplicate live `(path, Identity)` `ANNOUNCE_START` enforcement in `routed.rs`, and remove the unreachable `best`-route fallback in `kixel-net`'s `Router::step` alongside aligning `draft-lcurley-moq-lite.md`.

Non-goals: adding claim-less `Node`-named request forwarding or refactoring `Node::forward` (`quest/m4/route-forward-states.md`).

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11186](https://github.com/moq-dev/moq/issues/11186)): ✅ fix items 1 to 3 in `0.22.0` and delete the unreachable `self.best.get(&origin)` fallback in `Router::step` while aligning `draft-lcurley-moq-lite.md:365` (rejected: building claim-less `Node`-named forwarding through `State::forward`).

Note: `rs/moq-net/src/route/` moved to `rs/kixel-net/src/route/` in PR `#11083`.

1. **Grant-clamped `Above` segment count (`rs/moq-net/src/lite/subscriber/routed.rs:1129,1139`)**: Replace `crate::path::wire_depth` (splits on raw `/`, miscounting escaped `\/` in a grant prefix) with `path.parts().count()` (matching `routed.rs:790`, `kixel-net`, and JS `routed.ts`).
2. **Pre-`ANNOUNCE_OK` check on `!self.routing` (`rs/moq-net/src/lite/subscriber/routed.rs:701-736,798-825`)**: Track `answered` in `Routed` (or reject before early `Ok(())` returns on join overflow / empty filing) so an early non-routing `ANNOUNCE_START` never bypasses `Router::recv`'s `!peer.answering => Err(Error::Unasked)` guard (`rs/kixel-net/src/route/relay.rs:1524`).
3. **Duplicate live `(path, Identity)` on `!self.routing` (`rs/moq-net/src/lite/subscriber/routed.rs:701-769`)**: Enforce uniqueness of live `(path, Identity)` across Announce IDs on non-routing peers (per `draft-lcurley-moq-lite.md:346`) so a second `ANNOUNCE_START` cannot overwrite `peer.given` (`relay.rs:2588`) and let the first ID's `ANNOUNCE_END` delete the live entry (`relay.rs:2601`).
4. **Remove dead `best`-route fallback (`rs/kixel-net/src/route/relay.rs:2946-2951`)**: Delete the unreachable `self.best.get(&origin)` fallback in `Router::step()` (which `State::forward` at `node.rs:1233-1245` immediately turns into `UNROUTABLE` via `router.filed()`) and align `drafts/draft-lcurley-moq-lite.md:365` with `Node::forward` (a relay forwards `Node`-named requests only when holding a covering claim for `Node`, or waits via `awaits`; otherwise `UNROUTABLE`).
- Add regression tests for all four items in `rs/moq-net` and `rs/kixel-net`, and run `just drafts check`.

Public API: none. Wire: conforms to `moq-lite-07` and clarifies `draft-lcurley-moq-lite.md:365`.

## Closes

- [#11186](https://github.com/moq-dev/moq/issues/11186)

## Related

- [Route forward states](/quest/m4/route-forward-states.md) - later `Node::forward` refactor
