# [M] Encode a stats bucket's changed rows, not the whole snapshot

## Goal

A stats tick's bucket encoding (serializing the bucket body and diffing it into a merge patch)
costs in proportion to the rows that changed on this tick, not to every row the bucket holds,
while the bucket track's JSON stays byte-for-byte what readers get today. A tick that opens a
group, such as for a joiner's refresh, still writes the full snapshot and so every row. The rest
of the tick (`Registry::report` reading every held `(path, tier)`, rebuilding the bucket's rows)
still scales with held entries and is out of scope.

## Plan

Measured 2026-12-01 at `64ff4bb1d2`, in user instructions on one pinned core: one
`stats/tick/1000p_4t_10pct` tick costs 134.7M for 4,000 entries, `stats/roots/10000p_1r` 683.2M.
About 40% is `moq_json::diff::lockstep` and most of the rest serializing: every tick serializes the
whole bucket body (1,365,378 bytes there) and byte-diffs it against the last body, though a tenth
of the paths moved. So each byte a path's entry gains costs every tick, as
[moq-dev/moq#10013](https://github.com/moq-dev/moq/pull/10013)'s `announced` start did (+12%).

moq-json's memo skips an unchanged *root* entry for a byte compare, but `BucketBody`
(`rs/moq-stats/src/produce.rs`) nests every path under the one `tiers` root entry, so the memo
never skips a path. Candidates, to measure against each other:

- memoize per row: let moq-json's memo settle unchanged entries below the root, or encode the
  bucket's rows where the memo already reaches;
- build the merge patch straight from the rows whose readout changed on this tick, and serialize
  the full body only when a group opens. `SlotState::observe` cannot pick them: it stays true once
  a side ever moved, so it would include rows unchanged this tick.

First split the tick's cost so the bench reports bucket encoding apart from the registry readout
and row rebuild, then judge each candidate against the encoding share alone.

The JSON shape is public (`js/stats` and moq-stats' readers parse it), so neither may change it.
