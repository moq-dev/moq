# [M] Cut the many-path route's per-packet cost

## Goal

A connection that negotiated multipath costs less per packet, measured
against the one-path row of the same workload. Single path is the primary
focus, so the many-path rows hold no fixed budget over it (the maintainer
removed those on 2026-12-17); this quest cuts the gap where it is cheap to.

At [failover](https://github.com/moq-dev/moq/pull/11395)'s head the
one-stream receive of two packets read 5.90% over the one-path row at a
limit of one path, 5.91% at four, and 7.95% with an idle backup open.
[moq-dev/moq#12293](https://github.com/moq-dev/moq/pull/12293) frees the
one-path route's discarded handshake spaces, which takes 2.8% off the
one-path two-packet row (2,996,407 to 2,911,984) and leaves the negotiated
rows slightly below its base, so the gap widens to +8.19% at a limit of
one path, +8.18% at four, and +10.29% with the backup open. On that row,
`poll_timeout`'s fold over paths alone costs about 69,000 instructions
more than the one-path route's.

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

## Related

- [Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX](/quest/0.24/relay-fast-path/quic-engine.md) - rewrites the same loops; count after it if it lands first
