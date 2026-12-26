# [M] Hold every requested range to completeness

## Goal

Make cache-oracle completeness and feed accounting reject missing groups in
racing fetches and multi-range subscriptions, while allowing only the topology
that actually accepted a widen to feed a warm relay.

## Plan

- Change `Asked::follows` and `Report::fed` in
  `rs/moq-net/tests/integration/cache_oracle/check.rs` to account for the
  topology that accepted each tune. A widen recorded only for direct or cold
  views must not keep a warm feed alive or excuse an expired warm copy.
- Extend `complete` so `Request::Fetch` is checked when the reader was not
  cancelled, the publisher did not vanish, and no cache-pressure `Drop`/`OLD`
  verdict or applicable max-age boundary permits the group to be absent. A
  racing fetch with a missing warm answer, or with a `Drop`/`OLD` verdict when
  `case.capacity` is unset, must produce `Rule::Owed`.
- Derive expected groups and age exemptions per requested range. Include the
  history range beside a live range and every applied `Start::Oldest` widen,
  without letting a live range's narrow max age excuse a group covered only by
  history. Record one range-level age boundary helper for completeness. Keep
  existing late-group, retracted-group, cache-pressure eviction,
  and publisher failure exceptions explicit, including the known folded-OLD
  cases owned by
  [/quest/0.22.0/reopen-folded-old-groups.md](/quest/0.22.0/reopen-folded-old-groups.md).
- Add colocated oracle unit tests with synthetic `Report` values for a
  cold/direct-only widen, a missing racing fetch, and a missing history group
  beside a zero-age live range, plus a wrong `Drop`/`OLD` fetch with no cache
  capacity. Each test calls `judge` and asserts the exact `Rule::Expired` or
  `Rule::Owed` breach instead of testing a helper's shape.
- Run both exact sweeps
  `KIO_SIM_SCHEDULE=fifo KIO_SIM_PROBE=0 just test cache-oracle` and
  `KIO_SIM_SCHEDULE=random KIO_SIM_PROBE=1 just test cache-oracle` with several
  explicit `MOQ_CACHE_SEED` values. Compare `known bugs broke` counts against
  the same base runs, and inspect every new `Rule::Owed` or `Rule::Expired`
  breach even if the tolerance threshold passes. Run the JS replay if a new
  product vector is saved. A real product failure is filed separately and
  remains a strict failure until tracked, never added as an unowned `KNOWN`
  exception.

## Related

- [/quest/0.22.0/cache-oracle-soundness/README.md](/quest/0.22.0/cache-oracle-soundness/README.md)
- [/quest/0.22.0/cache-oracle-bugs/README.md](/quest/0.22.0/cache-oracle-bugs/README.md)
  - product fixes stay outside this oracle-only quest
