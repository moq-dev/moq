# [M] Split rs/moq-net/src/model/group.rs and track/state.rs into domain submodules

## Goal

Decompose `rs/moq-net/src/model/group.rs` (7,634 lines) and `rs/moq-net/src/model/track/state.rs` (5,684 lines) into cohesive private submodules under `rs/moq-net/src/model/group/` and `rs/moq-net/src/model/track/state/`, keeping every cache, lending, shedding, Verus proof, and public API invariant identical.

Non-goals: changing group storage, shedding, `Head` lending, `max_age` expiry, or Verus specifications; pruning `model/track/test.rs` or `model/group/test.rs` (owned by [prune-tests/moq-net](/quest/0.24/prune-tests/moq-net.md)).

## Plan

Child of [Split moq-net's largest production monoliths](/quest/0.22.0/split-moq-net/README.md).

Verified layout on `origin/main`:

- **`rs/moq-net/src/model/group.rs`** (7,634 lines; existing submodules `content.rs`, `log.rs`, `prefetch.rs`, `test.rs`):
  - Group metadata, stored entry wrappers, bounds, and warm/prefix state (~L130-L360): `Info`, `Partial`, `Stored`, `Entry`, `Bounds`, `Prefix`, `Warm`, `Frames`.
  - Core `GroupState`, outcomes, aborts, head/handoff, relay/flate/plain readers (~L361-L3838): `GroupState`, `Outcome`, `Abort`, `Fall`, `Adopted`, `Head`, `Extent`, `Handoff`, `Relay`, `Flate`, `Plain`, `Inflate`.
  - `Finished`, `EndWatch`, `Producer`, `Consumer`, and `Cursor` APIs (~L3839-L7634).
- **`rs/moq-net/src/model/track/state.rs`** (5,684 lines; currently a single file with 7 distinct `impl TrackState` / `impl<B> State<B>` blocks):
  - `Placement` and `Source` enums plus core `TrackState` lifecycle (~L7-L1630).
  - Generic `State<B>` and `TrackState` blocks split across group insertion/lookup, subscription/cursor range placement, fill/head lending, and expiry/eviction/teardown (~L1631-L5684, ending with `Tally`, `Drifting`, and `impl Producer`).

Steps:

1. Check `rs/moq-net/src/model/group.rs` and `rs/moq-net/src/model/track/state.rs` for any `verus_spec` / `verus!` / `proof!` annotations and read `rs/moq-net/verify-verus/` before moving annotated items so Verus module paths stay valid.
2. Extract cohesive private submodules under `rs/moq-net/src/model/group/` (beside `content.rs`, `log.rs`, `prefetch.rs`, e.g., `state.rs`, `codec.rs`, `producer.rs`, `consumer.rs`, `cursor.rs`) and convert `rs/moq-net/src/model/track/state.rs` into `track/state.rs` + `track/state/{...}.rs` grouped by responsibility (for example `groups.rs`, `readers.rs`, `fills.rs`, `expiry.rs`, `tally.rs`), preserving all existing `pub` / `pub(super)` / `pub(crate)` signatures and `#[cfg(feature = "...")]` gates verbatim.
3. Verify with `just ci`, `just api-diff --deny`, and `just rs verify` if any Verus-annotated file was touched.

Public API: none. Wire: none.
