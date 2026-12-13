# [M] Cut the many-path route's per-packet cost

## Goal

A connection that negotiated multipath costs well under the first-pass
budget of 8% more instructions per packet than one that did not, so the
budget `bench/kuic.py` holds the `*_negotiated` rows to can tighten. At
[failover](https://github.com/moq-dev/moq/pull/11395)'s head the one-stream
receive of two packets reads 5.90% over the one-path row at a limit of one
path, 5.91% at four, and 7.95% with an idle backup open, about 1,600
instructions under the budget, leaving the next feature on the many-path
route almost no room.

The merge-base of [moq-dev/moq#11516](https://github.com/moq-dev/moq/pull/11516)
already exceeds the budget on
`receive_lease_counted_negotiated4_backup[read/streams_1/packets_2]`
(3,273,428 instructions against 3,030,709, +8.01%). Use the Callgrind
per-function comparison against the one-path row to bring
`just bench-kuic count` back under budget.

## Plan

The overhead is a near-constant 180K to 240K instructions on the two-packet
receive rows, spread thin rather than in one place (Callgrind on
https://github.com/moq-dev/moq/pull/11395):
path lookups through `PathMap` (about 40K), the fold over paths in
`poll_timeout`, `observe_waits` and `arm_keep_alive` visiting every path,
and the `#[cold]` `many()` wrapper `forward.rs` routes each call through.
Take each in turn, counting the four counted suites against the merge-base
after each and keeping only what earns its cost:

- Keep the data path's slot beside its ID in `ManyState`, so per-packet
  lookups of the data path skip the `PathMap` search.
- Fold the per-path deadlines into `poll_timeout` only when one changed,
  behind a flag set where a path's timers move, as `ManyState::others_owe`
  gates `transmit_paths`.
- Visit only the paths whose state changed in `observe_waits` and
  `arm_keep_alive`, the same way.
- Inline into `many()` the forwards whose bodies are smaller than the call,
  and count the one-path rows to check the inlining costs `Conn<One>`
  nothing.

Then propose a tighter budget from the counts reached.

## Waiting

- Maintainer: once the counts land, what budget do the `*_negotiated` rows hold?
  - The counts reached plus a point of headroom (Recommended) - keeps the series honest and leaves room for the next feature
  - Keep 8% - no gate change, but regressions up to it go unnoticed

## Related

- [Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX](/quest/m4/relay-fast-path/quic-engine.md) - rewrites the same loops; count after it if it lands first
