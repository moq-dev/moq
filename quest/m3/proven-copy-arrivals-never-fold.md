# [M] A proven copy's arrivals never fold a gap its upstream would still answer

## Goal

A lite-07 copy (`TrackState::proven`) never treats a group as gone because its arrivals ledger folded the gap under pool pressure or past `MAX_RUNS`: a reader parked on that key waits for the upstream's answer (the group, or the publisher naming its start), as the subscription's proven tail does, while memory stays bounded. Rust and JS (`#arrivals` in `js/net/src/track.ts`) match.

## Plan

Found by the review of [moq-dev/moq#9883](https://github.com/moq-dev/moq/pull/9883), which stopped the subscription `Tail`'s proven ledger from folding. A proven copy builds its arrivals as a plain `Ledger` (`rs/moq-net/src/model/track.rs` `arrivals`). `arrival_grace` already treats it as never expiring, but `shed_arrivals` folds its oldest gaps to pay pool debt, and `Ledger::account` folds past `MAX_RUNS`. `poll_arrival` (`track.rs` near `self.arrivals.covers` / `folds_at`) then answers `Ok(None)` for keys the upstream would still deliver or name, so what a reader gets depends on the cache, against the root `AGENTS.md` cache rule.

Recommended: build the arrivals with `Ledger::proven()` once `TrackState::proven` is set (or when the copy learns it), so `give_up_oldest` forgets the lowest run instead of folding. Then decide what a reader below `Ledger::forgotten` gets: ask upstream through the existing miss/fill path rather than answering from the copy. Bill the forgotten runs the way the tail does.

Tests: a proven copy under pool pressure keeps a parked reader waiting on a gap until the upstream answers, in Rust and JS.

## Related

- [Steady broadcast memory growth](/quest/m1/steady-broadcast-growth.md) - the arrival ledgers' per-gap memory is one of its leads
