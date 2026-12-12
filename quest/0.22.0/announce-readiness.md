# [M] Let lite-07 readers finish while unrelated watches change

## Goal

A reader sees its initial announcements and can conclude that a broadcast
is missing as soon as every contributing session has answered its scope.
Continuous edits to disjoint prefixes cannot postpone that result. Keep
the Rust and JS discovery APIs and the published lite-07 wire unchanged.

## Plan

[Batching lite-07 watches](https://github.com/moq-dev/moq/pull/11422)
helps readers arriving together. The session-wide wait predates that
change. With 64 watches starting 10 ms apart on a simulated 40 ms round
trip, the first Rust hit took 40 ms and the first miss took 680 ms.

- Reproduce with mocked time in `rs/moq-net` and `js/net`. Deliver A's
  `SYNCED` while unrelated B awaits `ANNOUNCE_OK`. Hold B's reply and
  assert A completes, including an empty A and a new reader of an already
  complete A. Exercise a Rust `request` waiting on A's snapshot too.
  Keep the one-unanswered-edit rule and same-turn batching.
- In Rust's `lite/subscriber/routed.rs` and JS's `lite/routed.ts`, prove
  coverage from the current authorized requests that remain live. A
  covering parent or all relevant granted children must have synced.
  An empty list of missing replies cannot prove that an unsent request
  completed. Apply preceding claims and withdrawals before releasing
  readers. Keep existing lookup eligibility and ranking rules.
- With demand changing mid-edit, reconsider a deferred completion once
  coverage is known. A retiring request can receive late messages but
  cannot certify its replacement. Test parent/child swaps, hidden paths,
  split grants, cancellation, multiple sessions and changes during an
  unanswered edit. A wider grant still requires a subsequent edit's
  acknowledgement, even for an empty edit, and any new initial sets.
- Extend `session_watches` and `just js bench watches` with staggered
  opens and closes. Sweep prefix and reader counts, live and empty
  snapshots, duplicates and overlaps, and arrival spacing on either side
  of a round trip. Separate first claim, per-reader sync and missing
  lookup time from CPU time, retained memory, streams and wire bytes.
  Run the Rust and JS network tests and `just test interop --all`.

## Related

- [Request waits for route sync](/quest/0.22.0/request-waits-route-sync.md) - relies on timely completion before choosing a local claim
- [Fetch on sync](/quest/0.22.x/fetch-synced.md) - uses the same completeness signal
