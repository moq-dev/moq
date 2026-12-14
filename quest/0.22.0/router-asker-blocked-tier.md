# [S] Refuse a no-node request whose newer epoch only the asker reaches

## Goal

A lite-07 request that pins an `Identity`, names no `node`, and arrives from the peer that is
the only way to the newest epoch of its tier is never served a superseded epoch from the
origin. `Node::blocks` misses this today, verified by a multi-relay test in
`rs/moq-net/tests/integration/route_cluster.rs`.

## Plan

Found on [moq-dev/moq#11548](https://github.com/moq-dev/moq/pull/11548), which refuses an
unnamed-node request only when `Node::poll_forward` gives `None` and `Node::blocks` holds.
`blocks` ignores the asker: `Router::pick` resolves the tier across every claim. Suppose
epoch 2 is available only through the asking session's own route, or is filtered from it by
`Horizon::admits` (a marked claim shown to an upstream reader, or split horizon). Then
`pick` names epoch 2's claimant, `Router::step` has no way except back through the asker,
and `poll_forward` gives `None` while `blocks` is false. The publisher falls back to
`origin.lookup`. Its horizon filter runs before `Epochs::of`, so it never sees epoch 2 and
serves epoch 1.

- Resolve the tier as the asker sees it: a claim of the tier's precedence that the asker
  is excluded from (only reachable back through its session, or hidden by its horizon)
  blocks the tier. A claim of the same precedence through another way does not block it,
  which keeps moq-dev/moq#11548's regression test passing
  (`a_request_naming_no_node_takes_another_claimant_than_one_behind_its_peer`).
- Prefer giving `blocks` the asker's tag over a new verdict type. If that changes
  kixel-net's public API beyond an additive method, ask first: the `poll_forward` verdict
  enum was deferred to `0.23`.

Public API: possibly additive on `kixel_net::route::Node`. Wire: none.

## Related

- [moq-dev/moq#11548](https://github.com/moq-dev/moq/pull/11548) - added `Node::blocks` and the asker-agnostic refusal
