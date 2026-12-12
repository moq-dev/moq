# [M] Fix moq-cli HLS recorder directory lock, multi-codec master, and bounded playlist memory

## Goal

`moq export hls --output` (`rs/moq-cli/src/hls/record.rs`) reserves its output directory exclusively at startup so two concurrent recorders cannot clobber `master.m3u8`, accumulates all codecs seen per recorded rendition in `master.m3u8` across format reconfigurations, and bounds per-rendition playlist memory instead of retaining every written segment entry in RAM.

Non-goals: breaking public `moq-hls` APIs or changing `moq export hls` CLI flags.

## Plan

Combines three bugs in `rs/moq-cli/src/hls/record.rs`: [moq-dev/moq#10224](https://github.com/moq-dev/moq/issues/10224), [moq-dev/moq#10225](https://github.com/moq-dev/moq/issues/10225), and [moq-dev/moq#10227](https://github.com/moq-dev/moq/issues/10227).

Steps:
- **Exclusive directory reservation (`#10224`):** reserve the empty output directory atomically in `Recording::create` (using an OS file lock / exclusively held lockfile cleaned up on drop without tripping `create_slot_dir` or leaving unrecoverable stale locks after crashes) before awaiting broadcast availability.
- **Multi-codec master preservation (`#10225`):** accumulate distinct codecs seen per recorded `Slot` instead of overwriting `Variant.codec` on reconfiguration (handling both video and audio codec changes cleanly in `moq_hls::export::master::render` without breaking `moq-hls` public API).
- **Bounded playlist memory (`#10227`):** stop keeping every written `Entry` in `Playlist.entries: Vec<Entry>` for the lifetime of the recording; keep only header + previous-entry context and handle late header upgrades (such as `VERSION` 6 -> 8 on first gap) by streaming/rewriting from disk rather than holding all entries in memory.
- Add unit tests for concurrent recorder conflict, mid-recording codec reconfiguration, and bounded memory / late gap header upgrade.

Public API: none (at most additive internal helper in `moq-hls`). Wire: none.

## Closes

- [#10227](https://github.com/moq-dev/moq/issues/10227)
- [#10225](https://github.com/moq-dev/moq/issues/10225)
- [#10224](https://github.com/moq-dev/moq/issues/10224)
