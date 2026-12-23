# [S] Use Few for kixel-net Peer::told

## Goal

Move `moq-net`'s `Few` down into `kixel-net` (re-exported to `moq-net` behind the private `_wire` feature) and store `Peer::told` (`rs/kixel-net/src/route/relay.rs`) in `Few<I, Told<A>>` instead of `BTreeMap<I, Told<A>>` so a single-identity path avoids allocating an 11-entry `BTreeMap` leaf per viewer-broadcast pair, verified with before/after `listing` `retained_bytes` and `routes` benchmarks.

## Plan

Decided 2026-12-23 (maintainer, `/quest-import` triage of [#13334](https://github.com/moq-dev/moq/issues/13334)): ✅ move `moq-net`'s `Few` down into `kixel-net` behind the private `_wire` feature and switch `Peer::told` to `Few`, measuring `listing` `retained_bytes` before and after, and treat the `AnnounceEncoder` trie's `BTreeSet<u64>` (`rs/moq-net/src/lite/compress.rs:126-130`) as a separate measured step only if post-`Peer::told` measurements justify it (rejected: duplicating `Few` in both crates; bundling an unmeasured `AnnounceEncoder` trie rewrite unconditionally).

Culprit: [#8901](https://github.com/moq-dev/moq/pull/8901) (`feat(moq-net): the multicast route rule as a sans-IO router`) stored `Peer::told` as `BTreeMap<Path, BTreeMap<I, Told<A>>>`, allocating an 11-entry B-tree leaf (~1.1 KB by type sizes) for every `(viewer, broadcast)` even when a path holds a single identity.

1. **Move `Few` into `kixel-net` (`rs/moq-net/src/util/few.rs` -> `rs/kixel-net/src/few.rs` or `route` helper)**:
   - Move `Few<K, V>` (`rs/moq-net/src/util/few.rs:1-97`) into `kixel-net` as pure sync code (no `async` feature needed) so `kixel-net`'s sans-IO router uses it unconditionally, and re-export it behind `#[cfg(feature = "_wire")]` (`rs/kixel-net/Cargo.toml:29-31`, already enabled by `rs/moq-net/Cargo.toml:66`). This keeps `kixel-net` `0.1.0`'s non-`_wire` public API unchanged (`just api-diff --deny`). Add doc comments on the type, variants, and methods (`rs/kixel-net/src/lib.rs:21` enables `#![warn(missing_docs)]`).
   - Add the derives and methods `Peer::told` and map callers need: `#[derive(Clone, Debug, PartialEq, Eq)]`, `#[cfg_attr(test, derive(Hash))]` (required by `Peer`'s derives at `rs/kixel-net/src/route/relay.rs:720-721`, `model_state`, and `check()`), `len(&self) -> usize`, and value/entry iteration (`values(&self)` / `iter(&self)`).
   - Switch `rs/moq-net/src/util.rs:7-8, 17-18` and `rs/moq-net/src/lite/publisher/routed.rs:48, 118, 143, 153-157, 235-236` to import `kixel_net`'s `_wire` `Few` (keeping `Few::One`/`Few::Many` accessible for `Copies::within` at `routed.rs:153-157`, or exposing an equivalent range/prefix helper).
   - Port `rs/moq-net/src/util/few/tests.rs` cleanly: `rs/kixel-net/Cargo.toml:42-46` does not depend on `proptest`, so test `Few` in `kixel-net` with deterministic/exhaustive checks (covering `len`, `values`/`iter`, `Clone`, `PartialEq`, `Hash`, and single/many transitions) without adding a new dev-dependency (or keep the `proptest` check in `moq-net` exercising `kixel_net`'s `Few`).

2. **Switch `Peer::told` to `Few<I, Told<A>>` (`rs/kixel-net/src/route/relay.rs`)**:
   - Change `Peer::told` (`rs/kixel-net/src/route/relay.rs:748`) from `BTreeMap<Path, BTreeMap<I, Told<A>>>` to `BTreeMap<Path, Few<I, Told<A>>>`.
   - Update its call sites:
     - `Router::held` (`line 1385`) and `Router::kept` (`line 3840`): `.map(Few::len)`.
     - `Router::edit` (`line 1571`), `Router::reshape` (`lines 1633-1636`), and `Router::export` (`lines 3648-3672`): already use `remove_region`, `keys`, `get`, `get_mut`, `entry().or_default().insert`, `remove`, and `is_empty`.
     - `Router::check` (`lines 4135-4157`): build `BTreeMap<Path, Few<I, Told<A>>>` so `assert_eq!(state.told, told, ...)` compares directly.

3. **Measure and decide on `AnnounceEncoder` trie**:
   - Run `cargo bench -p moq-net --features _fuzz --bench claims -- listing` (`rs/moq-net/benches/claims.rs:254-285`, checking `listing[10v_1000b]` `retained_bytes` per item) and `cargo bench -p moq-net --features _fuzz --bench routes` (`rs/moq-net/benches/routes.rs`) before and after the `Peer::told` change, recording the numbers in PR `## Validation`.
   - Only if post-`Peer::told` `listing` measurements show `AnnounceEncoder`'s trie `Node::ids: BTreeSet<u64>` (`rs/moq-net/src/lite/compress.rs:126-130`, where `Trie::longest` calls `node.ids.last()`) still warrants it, apply and measure that change as a second verified step; otherwise leave `compress.rs` untouched.
   - Run `kixel-net` route tests (`cargo test -p kixel-net`), `moq-net` routed publisher tests, and `just check`.

## Closes

- [#13334](https://github.com/moq-dev/moq/issues/13334)

## Related

- [Make GOAWAY session-scoped and stop sending DRAIN](/quest/0.22.0/session-scoped-goaway-draining.md) - also edits `rs/kixel-net/src/route/relay.rs`
- [moq-dev/moq#13324](https://github.com/moq-dev/moq/pull/13324) - merged PR that introduced `moq-net`'s `util::Few` for `routed.rs` `Told`
- [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303) - open PR editing `rs/kixel-net/src/route/relay.rs`
- [moq-dev/moq#13336](https://github.com/moq-dev/moq/pull/13336) - open PR editing `rs/kixel-net/src/route/relay.rs`
