# [M] moq-rtmp's vendored RTMP becomes ktmp in kodecs

## Goal

kodecs publishes `ktmp`, the networking-agnostic RTMP handshake, chunk codec,
AMF0, and session state machines now vendored in `rs/moq-rtmp/src/rml`, with
moq's hardening (bounded state, no panics on malformed input). moq-rtmp keeps
its ingest gateway and depends on `ktmp` by version.

## Plan

Agent decisions (2026-11-29, /quest-plan):

- Extract with history (`git filter-repo --path rs/moq-rtmp/src/rml`),
  keeping the rml_rtmp and rml_amf0 license and attribution, and the module
  doc's record of each upstream commit checked.
- The fuzz targets in `rs/moq-rtmp/src/fuzz.rs` that reach only rml code move
  with it; the gateway's stay.
- The [vendor sync's rml child](/quest/m3/vendor-sync/rml.md) moves to
  kodecs's quest tree; delete it here, carrying its Plan over.
- Name chosen by the maintainer (2026-11-29): `ktmp` (rejected: `krtmp`,
  which keeps "rtmp" searchable on crates.io; mitigate with the crate's
  keywords and description).

Public API: moq-rtmp exposes no rml types today; confirm with `just api-diff`.
Wire: none.

## Required

- [kodecs repository](/quest/m2/kodecs/repo.md) - somewhere to publish ktmp from
