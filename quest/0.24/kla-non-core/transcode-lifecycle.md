# [L] Prove moq-transcode rung, warm-session, and billing lifecycle with klaw

## Goal

Extract and exhaustively check `moq-transcode`'s demand-driven rung serving, shared live decode feed, warm encoder and decoder pool lifecycle, retirement draining, and billing meter edges (`rs/moq-transcode/src/{rung,ladder,feed,active}.rs`) with `klaw` and `klaw::live` in `cargo nextest`, proving zero leaked encoder/decoder sessions, deadlock-free retirement across concurrent fetches, and truthful billing updates.

Non-goals: real GPU/codec encoding, bitrate or QP tuning, video quality metrics, or standalone `.tla` specs.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan`):
- ✅ Use `klaw 0.6.0` (`Machine` + `klaw::live`) for the concurrency, drain, and liveness lifecycle, and wait for [moq-dev/moq#12845](https://github.com/moq-dev/moq/pull/12845) (replacing [moq-dev/moq#11257](https://github.com/moq-dev/moq/pull/11257)) so warm encoders and the decoder pool are proved together rather than redone (rejected: running before warm sessions merge; waiting on `klaw::history`). If `#12845` closes unmerged, drop the warm-pool transitions and prove the baseline rung, feed, and billing lifecycle.

Scope:

1. **Rung serving, live vs fetch, and warm-session lifecycle (`rung.rs`, `ladder.rs`, `feed.rs`)**:
   - Model demand `used`/`unused` edges, concurrent group fetches bounded by `MAX_CONCURRENT_FETCHES`, session budgets, shared live decode `Feed` subscribers, and warm encoder/decoder pool acquire, release, idle eviction, and shutdown transitions.
   - Prove `NoLeakedSessions` (`klaw::live`: once demand ceases or the source/ladder closes, every encoder/decoder session and feed handle returns to idle or closes), `OpenGroupFinishesOnIdle` (going `unused` finishes the open live group cleanly rather than aborting it mid-group), and `FetchCapRespected`.
2. **Resize retirement and fetch-vs-retire races (`rung.rs`, `ladder.rs`)**:
   - Model `Retire` firing while a live group is open and fetches are queued or in flight.
   - Prove `RetireDrainsInFlightFetches` (`klaw::live`: retirement waits for accepted fetches to finish without deadlocking, returns retryable `Cancel` to new fetches on a retained rung while draining so callers can retry groups still published by live/in-flight work, drops the track at the group boundary, and answers `NotFound` once the retired rung is no longer available).
3. **Billing cursor and counters (`active.rs`)**:
   - Model `active::Consumer` and `Meter` across ladder resolution, resize retirement, zero-frame rung pruning, and an in-flight fetch beating retirement to encode after the rung became unpublished.
   - Prove `PublishedFlagTruthful`, `EncodingEdgeConsistent`, `NoUnboundedRetiredHandles`, and `CountersNeverLost` (an unpublished handle that encodes after retirement is re-reported as encoding while staying `published = false`, and handles that encoded stay retained).
4. Include witness (`find`) or negative-control checks for every safety and liveness property. Fix small non-breaking root causes inline; file reproducible fix quests for larger ones.

Public API: none. Wire: none.

Decided 2026-12-22 (maintainer, 0.22 release audit): `#12845` is reverted to `0.23` ([moq-dev/moq#13279](https://github.com/moq-dev/moq/pull/13279)), so drop the warm-pool transitions here and prove the baseline `moq-transcode` rung, feed, and billing lifecycle.

## Related

- [Cold transcode rungs serve bounded Start::Time subscriptions under a Sessions budget](/quest/0.24/transcode-cold-bounded-window.md) - cold-rung `Start::Time` window readiness under session budgets
- [Pace moq-transcode cold-start decode from compressed source groups](/quest/0.24/transcode-compressed-cold-backlog.md) - cold-start compressed backlog pacing and device memory release
