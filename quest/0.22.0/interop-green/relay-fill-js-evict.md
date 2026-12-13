# [M] A JS relay copy refills what it evicted below its feed start

## Goal

Interop's `JavaScript peers` step (`just test js-peers`) passes `relay_fill::relay_fill_javascript` on
lite-07 again: after the JS relay's `evict`, a new subscription asking for every
group gets groups 0 to 2 from upstream, not only the groups at or after the
copy's feed start. A cache answers only what it can prove upstream would answer
and otherwise asks upstream (`AGENTS.md`).

## Plan

Found in scheduled Interop [47080476045](https://github.com/moq-dev/moq/actions/runs/47080476045)
(`848dc39221`, 12-03):

```
panicked at rs/moq-tokio/tests/integration/relay_fill.rs:322:59:
moq-lite-07-wip evicted by the copy: got {3000: "group 3", 4000: "group 4"}, wanted {0: "group 0", 1000: "group 1", 2000: "group 2", 3000: "group 3", 4000: "group 4"}
```

The `narrow` and `below the start` cases passed. The 12-02 run
[46817302001](https://github.com/moq-dev/moq/actions/runs/46817302001)
(`caebaed0d3`) passed what was then the `Relay fills` step, so the break is in
`caebaed0d3..848dc39221` (71 commits). Earlier relay-fill failures were
different cases (11-29's `lite-05 narrow`, fixed; 11-28's one-off
`below the start`).

`js/net` suspects in the window, most likely first:
[moq-dev/moq#10167](https://github.com/moq-dev/moq/pull/10167) (what a JS copy
marks as accounted below its feed start when it forgets old drop records:
`#forgot`, `Ledger.accountUnder`, exactly the missing keys),
[moq-dev/moq#10364](https://github.com/moq-dev/moq/pull/10364) (preserve fill
verdicts), [moq-dev/moq#10176](https://github.com/moq-dev/moq/pull/10176) (fill
under the resume point), [moq-dev/moq#10307](https://github.com/moq-dev/moq/pull/10307),
[moq-dev/moq#10366](https://github.com/moq-dev/moq/pull/10366), and
[moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178).

Reproduce with `just test js-peers` (it runs `relay_fill::`; revisions in the
bisect window still name the recipe `just test relay-fill`), bisect over the `js/net` commits in the
window, and fix the JS copy so evicted groups below the feed start are filled
from upstream rather than counted as accounted. If the Rust relay shares the
rule, keep `rs/moq-net` in step (Cross-Package Sync). If the cause turns out to
be the cache keeping a publisher's skips after forgetting them, coordinate with
[moq-dev/moq#10300](https://github.com/moq-dev/moq/issues/10300) and
[moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446) (lite-07 cache
parity) instead of duplicating them.

Public API: none expected. Wire: none.

## Related

- [lite-07 stream-credit fetches](/quest/0.22.0/interop-green/stream-credit-fetch.md) -
  the other lite-07 Interop break in a nearby window
