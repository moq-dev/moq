# [L] Add containers, catalogs and JSON tracks to the facade

## Goal

`rs/moq-facade` covers what `rs/moq-ffi`'s `media` and `json` modules offer today, from `hang`, `moq-mux` and `moq-json`, and still exports through rust2 with no refusals.

## Plan

- `media.rs` is `moq-ffi`'s largest module. List what the Python, Swift, Kotlin, Go and C++ wrappers use from it before re-exporting anything.
- `moq-mux`'s container and catalog types are generic. Name each instance the bindings need, since the exporter exports only instances the facade names.
- Add every new item to the crate's `moq-ffi` map.

Check: extend Nightly's C program to publish an fMP4 broadcast with its catalog and read the same frames back, and to round-trip a JSON snapshot track.

Public API: none, since the crate is unpublished. Wire: none.

## Required

- [Add the facade crate with sessions, publishing and subscribing](/quest/0.22.x/ffi-facade/core.md) - creates the crate, its export recipe and the map
