# [M] Retain idle tracks under per-object store lifecycle expiry in moq-archive

## Goal

While a broadcast stays live under `moq_archive::producer::Config::info_refresh`, every track (including idle tracks such as `catalog.json`) periodically refreshes both its `.info` and its newest stored object(s), matching `Dvr`'s retention invariant under per-object store lifecycle expiry while letting older superseded segments expire on schedule.

## Plan

Settled 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11381](https://github.com/moq-dev/moq/issues/11381)):
- ✅ Periodically overwrite `.info` and only the newest stored object(s) (`self.newest`: the latest media/data object plus any trailing end-only continuation) of idle tracks while the broadcast stays live under `Config::info_refresh`, restoring `Dvr`'s retention invariant under per-object lifecycle expiry while older superseded segments expire naturally (rejected: refreshing only `.info` and leaving idle catalog retention to publishers or downstream; closing without handling idle tracks in `moq-archive`).

Verified state on `main`:
- `Config::info_refresh` (added in [moq-dev/moq#11346](https://github.com/moq-dev/moq/pull/11346), `rs/moq-archive/src/producer/mod.rs` and `track.rs`) rewrites `.info` only right before `Track::write` stores a new object and writes nothing for an idle track.
- By contrast, `Dvr` (`rs/moq-archive/src/producer/track.rs:524`) only deletes `superseded` objects and always keeps `self.newest` while the broadcast is live. Under a store lifecycle rule that expires every object by upload age (such as Backblaze B2 `r<days>/`), an idle track like `catalog.json` (emitted once at stream start) loses both `.info` and its latest object once the lifecycle window elapses, leaving active video and audio tracks unreadable.

Implementation guidance:
- When `Config::info_refresh` is `Some(interval)`, schedule a periodic refresh timer in `Track::idle` and `Track::run` while the broadcast is still recording (stopping once the broadcast ends or `Finisher` seals the archive, so ended archives expire naturally).
- On each refresh tick past `interval`, overwrite `.info` and every key in `self.newest` with their exact immutable stored bytes via plain overwrite PUT (`PutMode::Overwrite`, matching `.info`'s existing rewrite semantics even when `exclusive = false`, since finalized archive objects never change for a key).
- Retain the stored bytes of `self.newest` in memory (bounded to the latest object plus any trailing end-only continuation per track; loaded on resume when `info_refresh` is set, or fetched once on first refresh) so steady-state refreshes issue no extra GETs.
- Update `Config::info_refresh` rustdoc to describe idle-track `.info` and newest-object refresh behavior.
- Add tests with simulated time and an expiring object store proving an idle track (`catalog.json` published once at start) stays readable past the lifecycle window while an active track's old superseded objects expire and its recent window + `.info` remain readable, including across producer resume and clean `Finisher` shutdown.

Downstream follow-up: [moq-dev/moq.pro#6282](https://github.com/moq-dev/moq.pro/issues/6282) tracks updating `moq.pro`'s archive storage billing meter (`quest/m1/archive/record.md`) so it accounts for repeated overwrite PUTs on each track's newest object key alongside `.info`.

Public API: none (reuses `producer::Config::info_refresh`). Wire/stored format: none (overwrites identical immutable bytes at existing keys).

## Closes

- [#11381](https://github.com/moq-dev/moq/issues/11381)
