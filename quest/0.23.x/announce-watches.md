# [L] Open independent lite-08 watches on shared announcement streams

## Goal

A client can start watching a prefix without waiting for another prefix's
answer. Each watch gets its own initial snapshot, live changes and
cancellation. Keep one unidirectional Announce Stream per direction,
the Rust and JS discovery APIs, and byte-compatible lite-07 rollout.
Keep relay routing and cache hints out of edge discovery.

## Plan

Decided 2026-12-12 (maintainer). ✅ Pipeline watches by ID on the shared
streams. Reject a bidirectional stream per watch. With 1,024 empty
watches that prototype held 26.3 MiB across the two Rust endpoints,
versus 4.5 MiB on lite-07. Reject serializing independent opens behind
an edit acknowledgement. With 1,024 disjoint live watches arriving 10 ms
apart on a simulated 40 ms round trip, a JS experiment pipelining opens
matched the separate streams at 40 ms p95 to sync. An experimental JS
lite-07 readiness fix took 80 ms. These local prototypes covered opens
only. Reproduce the comparison with the landed fix and the repository
benchmarks before relying on those figures.

- Apply the new framing to `moq-lite-08-wip` edge sessions. Keep the existing edits and route batches on `moq-lite-07`. Never mix routing floors with watch IDs.
- On the edge, one request opens one `(prefix, Hidden)` watch. Keep
  lite-07's implicit, increasing IDs in request order.
  Cancel by watch ID. Replace prefix-set edits, `More`, `ANNOUNCE_OK`
  and the one-unanswered-edit restriction. Batch writes without making
  unrelated requests one transaction.
- Scope each response to its watch ID, including `SYNCED`. Keep claim
  IDs and path compression local to that watch so cancellation can drop
  its state immediately. Never reuse a watch ID. Skip in-flight replies
  for cancelled watches without retaining their histories. Reject unknown
  future IDs, invalid live claim references and duplicate completion.
  Share identical local watches. A narrower reader reuses a live covering
  watch when its grant and hidden coverage suffice, including immediate
  completion if already synced. Overlap must not duplicate a visible claim
  or withdraw another watch's copy when one reader leaves.
- Preserve identity, the `Minted` flag, epoch, covering depth, availability
  and hidden-path filtering. Apply initial claims and any intervening
  updates or withdrawals before exactly one `SYNCED` for the entire
  authorized watch. Keep `poll_synced` relative to the immediate peer.
  A relay answers from what it currently holds without waiting on its
  upstreams. Test an empty snapshot while an upstream stalls, followed
  by a live claim when it recovers. The consumer still waits for each
  session feeding its scope and drains the preceding events. Unrelated
  changes cannot postpone completion. Failure before sync proves no absence.
- ✅ On grant widening reopen only affected watches under fresh IDs and
  wait for their new `SYNCED`. Reject the lite-07 empty edit handshake
  here. Filter revoked coverage immediately. Exercise stale replies,
  overlapping grants, a replacement cancelled before sync, and rapid
  narrowing and widening. Never expose an unauthorized path.
- Bound active watches, prefix bytes and claims across the session,
  including empty and overlapping watches. Under backpressure retain
  desired state per key and preserve snapshot and withdrawal ordering.
  Give ready watches turns at the writer. Shared transport stalls still
  affect both watches. Test a paused reader, cancellation storms, finite
  credit, teardown and concurrent media without adding a timer.
- Land the draft, `rs/moq-net`, `js/net`, shared codec fixtures and
  mixed-version interop together. Keep negotiation opt-in. The Kixel
  service owns the relay protocol split. Test edge watches without
  depending on a Kixel session. Run `just check`, `just drafts check`
  and `just test interop --all`.
- Compare against the fixed lite-07 baseline on the same Rust and
  Chromium workloads, including bursts, staggered demand, nested and
  overlapping watches, churn and a large snapshot beside a small one.
  Report memory across both ends, CPU time, bytes, stream use, first
  claim, negative lookup and sync latency. Separate local work from
  simulated network time. Require an improvement over that baseline
  before promoting the new framing.

Public API stays unchanged. Only the unpublished lite-08 wire changes.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - ships routing-stripped `moq-lite-08-wip` edge sessions in Rust
- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - ships routing-stripped `moq-lite-08-wip` edge sessions in JS

## Related

- [Enable kixel-00-wip by default in moq-relay and run mixed-cluster acceptance](/quest/0.23/kixel-net/lite-08-and-defaults.md) - sibling `0.23` cluster default promotion (edge watches do not depend on a Kixel session)
