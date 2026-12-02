# [M] Keep a publisher's skips past the cache forgetting their records

## Goal

A track's own publisher answers a key it skipped the same way however long ago it skipped it and however full its cache is, in Rust (`moq-net`) and JS (`@moq/net`): a new `Requests` handle can never create a skipped key, and a reader asking later never reads a skipped key as not found, while the state stays bounded.

## Plan

Split from [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md). Skip runs live in `TrackState::drops`, billed to the pool and forgotten when the pool sheds them (`pay_debt` -> `shed_drops` -> `forget_drops`) or their expiry window passes. Two symptoms:

- Re-creation: once a skip that the last handle's release recorded ages out, a new `Requests` handle can create the skipped key.
- Time-dependent answers: under pool pressure the publisher forgets the skips between its appends, so a reader asking later reads them as not found where an earlier one read them skipped. Readers' own records charge the same pool, so how many readers look decides how soon. Repro: the Rust harness's `a_time_start_in_an_evicted_group` with a pool of `3 * 64` bytes instead of `two()`. A direct read gets `gap 2500..3001 not found, group 4000` while it still holds the skip `3001..4000`. A warmed relay asks after it is shed and reads `gap 2500..4000 not found`.

Direction from the Remains it came from: a write boundary that outlives the skip record, below which a create is refused and an unrecorded key answers as skipped. Check that against out-of-order creates through `Requests`, which keep the keys below a created group owed while a handle lives.

## Related

- [exact-fill-drops](/quest/m3/exact-fill-drops.md) - also bounds a publisher's verdict records without letting the cache decide them
