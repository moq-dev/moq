# [XS] Share AV1 av1C configuration parsing between FLV and Matroska in moq-mux

## Goal

FLV AV1 import (`rs/moq-mux/src/container/flv/import.rs`) decodes `av1C` records through `mp4_atom::Av1c::decode_body` and `av1_from_av1c` (matching Matroska import), deleting the duplicated manual bit-unpacking in `config_from_av1c` and validating reserved bits consistently while preserving the original record bytes as `description`.

Non-goals: changing public `moq-mux` APIs or catalog output for valid streams.

## Plan

Tracked in [moq-dev/moq#10203](https://github.com/moq-dev/moq/issues/10203).

Steps:
- Replace `config_from_av1c` (`rs/moq-mux/src/codec/av1/mod.rs`, called by `rs/moq-mux/src/container/flv/import.rs`) with the shared `mp4_atom::Av1c::decode_body` + `av1_from_av1c` helper used by `rs/moq-mux/src/container/mkv/import.rs`, preserving the original raw `av1C` bytes in `description`.
- Delete dead manual bit-unpacking code and add unit tests covering both valid FLV AV1 sequence headers and malformed reserved bits.

Public API: none. Wire: none.

## Closes

- [#10203](https://github.com/moq-dev/moq/issues/10203)
