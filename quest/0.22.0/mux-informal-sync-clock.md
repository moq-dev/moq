# [S] Treat sync.clock as informal wall-clock metadata in moq-mux

## Goal

Treat `sync.clock` as informal wall-clock metadata in `rs/moq-mux` so catalog writes never fail with `UnmappableTimestamp` when `host_now < sync.clock.wall`, allowing `moq-transcode` and other derivatives stamping from source timestamps to mirror a source catalog's `sync.clock` freely even when the source's wall clock runs ahead of the local host, without forcing local capture-clock re-anchoring.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12524](https://github.com/moq-dev/moq/issues/12524)):

- ✅ Treat `sync.clock` as informal wall-clock metadata in `moq-mux` rather than coupling catalog writes to host capture-clock re-anchoring (rejected: explicit separate derivative-clock mode while keeping strict host-clock adoption; closing to require synced host clocks).

Context: `adopt()` in `rs/moq-mux/src/catalog/producer.rs:260` calls `Clock::adopted` -> `Clock::mapped` (`rs/moq-mux/src/clock.rs:285`), which returns `UnmappableTimestamp("root clock ... puts PTS zero after now")` whenever the advertised `sync.clock` puts PTS zero ahead of the local host's wall clock. `moq-transcode`'s `Derived::new` mirrors `source.sync.clock` via `modify()` while stamping from source timestamps (never from the producer's host clock), so any source >~10 s ahead of the local host terminates `Transcoder::run` with `UnmappableTimestamp`.

Steps:

- Decouple catalog `sync.clock` metadata from host-clock adoption in `rs/moq-mux/src/catalog/producer.rs` and `rs/moq-mux/src/clock.rs`: allow `Config::with_catalog` and `Producer::modify()` to write any structurally valid `hang::catalog::Clock` without checking `host_now >= sync.clock` or re-basing the local capture `Clock` against it.
- Preserve `Clock`'s own validation where local host instants are actually mapped to PTS, and update `an_unadoptable_root_clock_is_refused` and sibling catalog-clock tests in `rs/moq-mux/src/catalog/producer.rs` to match informal metadata semantics.
- Add regression tests in `rs/moq-mux` and `rs/moq-transcode` (under simulated `kio` clocks) confirming a source whose `sync.clock` PTS zero is minutes ahead of the local host is mirrored cleanly without `UnmappableTimestamp`.

Public API: none (relaxes `UnmappableTimestamp` refusal on catalog `sync.clock` writes). Wire: none.

## Closes

- [#12524](https://github.com/moq-dev/moq/issues/12524)
