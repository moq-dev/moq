# [L] Reshape route reads in place when a grant narrows or widens

## Goal

Narrowing or widening a grant reshapes `kixel-net` and `moq-net` route reads in place so cost scales with changed visibility and boundary claims (logarithmic in retained subtree size) without replaying retained claims or sending spurious wire changes.

## Plan

Imported 2026-12-15 (split from [moq-dev/moq#11907](https://github.com/moq-dev/moq/pull/11907)). Narrowing a grant from `a` to `a/live` and widening it back should keep claims that remain visible in place rather than tearing down and remounting the read.

- Add a dedicated local reshape operation to `kixel-net`'s `node::Stream` (`rs/kixel-net/src/route/node.rs`) and `Router` (`rs/kixel-net/src/route/relay.rs`), separate from wire `Msg::Ask`. Preserve `Outbox` ordering across prior output, `Edited` and `Synced` markers, and output from later edits, covering queued changes and a peer edit in flight.
- In `Router::rewatch`, skip subtrees retained by both the old and new reads in both directions. Re-evaluate `shown_to` at the boundary, including covering claims that move their presentation and hidden paths.
- Use reshape in `moq-net`'s `Answer::renarrow` and `Answer::regranted` (`rs/moq-net/src/lite/publisher/routed.rs`): retain mounts, holds, and announced identities inside kept subtrees, visit only removed or newly exposed spans and their boundaries, and keep grant markers before the next `ANNOUNCE_OK` and each initial set before its `SYNCED`. Keep Rust (`moq-net`) and JS (`@moq/net`) answers consistent.
- Verify differentially against a fresh read in both directions, including the publisher's `rederived` oracle, overlapping edits, and stalled output.
- Report `swole sim` before and after for `narrow`, `revoke`, and the `claims` churn rows in `rs/moq-net/benches/claims.rs`.

Public API: additive local reshape operation on `kixel_net::route::{Router, node::Stream}` (`moq-net` public API unchanged). Wire: none.

## Closes

- [#12008](https://github.com/moq-dev/moq/issues/12008)
