# [S] Release the broadcast lock before waking catalog readers

## Goal

A host resuming a catalog read inline can call back into the broadcast during a catalog edit or finish without deadlocking.

## Plan

Found in review of [moq-dev/moq#11650](https://github.com/moq-dev/moq/pull/11650). In `rs/moq-ffi/src/media.rs`, `MoqMediaCatalogProducer` commits changes and finishes inside `with_state`. The inner `kio::hold()` in `rs/moq-mux/src/catalog/producer.rs` releases its wakes before the outer broadcast mutex unlocks.

Decided 2026-12-14 (afk, /quest-afk): Check an outer `kio::hold()` before taking the broadcast lock so catalog mutations stay serialized and reader wakes run after unlock. Exercise both a commit and finish with a parked reader that resumes inline and calls back into the broadcast.
