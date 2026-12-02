# [M] A parked read over many deferred gaps re-polls in constant time again

## Goal

Re-polling a parked `track::Subscriber` read over a feed holding deferred gaps costs the same small constant at 4096 gaps as at 16, as it did before [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961). `rs/moq-net/benches/track.rs`'s `track_sparse_poll/{untimed,timed}/4096` return to tens of nanoseconds, and no gap count between 256 and 4096 shows a cliff.

## Plan

Found 2026-12-02 by the triage of Nightly [46804888103](https://github.com/moq-dev/moq/actions/runs/46804888103) (`8d36b4c11a`): the paired `moq-net/track` run confirmed `track_sparse_poll/timed/4096` at 3.64 ms against 30.6 ns at the base `64ff4bb1d2`. Its two 200-second confirm rounds also pushed `Nightly (Rust bench targets)` past its 55-minute step.

Bisected with `cargo bench -p moq-net --features async --bench track -- 'track_sparse_poll/timed/4096$'` over the commits in `64ff4bb1d2..8d36b4c11a` that touched `rs/moq-net`, `rs/kio`, or `Cargo.lock`: 24.6 ns at `d5c8329033`, 3.5 ms at `71e0781c8f` ([moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961), append-only `track::Producer` and local/relay cache parity). On `main` at `e4d97c36fa`: `untimed` 21 ns at 16 and 256 gaps but 0.9 ms at 4096, and `timed` 21 ns, 21 ns, and 2.1 ms. A cliff, not a slope: find the threshold first (sweep 512, 1024, 2048), since a bound crossed between 256 and 4096 (a capped table spilling to a rescan, or an early exit that stops applying past a size) explains it better than a per-gap walk.

The bench's module doc states the contract: "the repeat parks again without walking, so a slope over the gaps means a repeated read revisits them again". Fix the read path so a repeat parks without walking the gaps, rather than shrinking the bench. Measure the fix as the 11-29 and 12-01 bisects did: user instructions per call on one pinned core, before and after, beside the wall-clock bench.

Decided 2026-12-02 (maintainer, /quest-plan): ✅ m1, ranking it ahead of m3 so it likely lands before 0.22 ships #9961, though the cut does not wait on it (rejected: m0, blocking every release; m3, the routing for a weekly bench regression). It is listed among m1's exceptions in [the questline](/quest/README.md).

Public API: none. Wire: none.

## Related

- [Scheduled CI passes on main](/quest/m0/nightly/README.md) - the 12-02 triage that found it
