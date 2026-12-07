# [XS] Preserve Annex-B export source when catalog updates metadata in place

## Goal

`moq_mux::codec::annexb::Export` updates metadata in place when a catalog update still reads the same track (`source.reads(...)`), stopping live H.264/H.265 exports from dropping inter frames when `bitrate` or `sync.interval` updates.

Non-goals: changing `mkv`, `ts`, or `fmp4` exporters.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10887](https://github.com/moq-dev/moq/issues/10887).

Root cause verified on `main`: `rs/moq-mux/src/codec/annexb/export.rs:148-172` compares the full `VideoConfig` struct (`t.config == *config`) and rebuilds `ExportSource` with `joining: true` whenever any field (such as periodic `bitrate` estimates) changes. Rebuilding mid-group skips all remaining inter frames until the next keyframe. `mkv`, `ts`, and `fmp4` exporters already avoid rebuilding when `source.reads(&self.source, name, config)` holds, and `fmp4` (`rs/moq-mux/src/container/fmp4/export.rs:563`) calls `source.note_catalog(config)` to refresh in-band decoder description state in place.

Steps:
- Add a deterministic regression test in `moq-mux` where a catalog update adds `bitrate` after a group's keyframe is read and verifies every inter frame of that group is still exported.
- Update `annexb::Export::update_catalog` to reuse `source` and `joining` when `t.source.reads(&self.source, name, config)` holds (rebuilding only `convert` if container/description changed, and calling `source.note_catalog(config)` following `rs/moq-mux/src/container/fmp4/export.rs:563`).

Public API: none. Wire: none.

## Closes

- [#10887](https://github.com/moq-dev/moq/issues/10887)
