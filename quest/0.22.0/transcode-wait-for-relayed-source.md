# [S] moq transcode waits out a relayed source refusal

## Goal

`moq transcode` started before its source publisher, over a relay whose on-demand route (a dynamic claim or relay prefix) covers the source path, waits for the publisher instead of exiting with "transcoding failed". Encoding failures still end the command.

## Plan

Found in https://github.com/moq-dev/moq/pull/11474, which made every other `moq-cli` follower wait for a broadcast that is not served yet. Over a session, the relay's route is handed out as a provisional broadcast whose catalog subscription fails with `NotFound`. The other one-shot followers ask for the catalog first (`rs/moq-cli/src/follow.rs` `Follower::source`) and skip an identity whose catalog fails. `transcode` cannot: it announces its derivative before the source catalog answers (`transcode::tests::a_source_restart_replaces_the_derivative_while_its_catalog_is_pending`), so the failure surfaces from `Transcoder::run` as a generic error, and the command exits.

Reproduce with the in-memory session setup in `rs/moq-cli/src/follow/test.rs` `a_relayed_refusal_waits_for_the_publisher`, driving `transcode::Following::run`.

## Waiting

- Maintainer: How should `moq transcode` tell a source catalog that failed before answering from an encoding failure?
  - Typed error (Recommended) - `moq-transcode` reports a source catalog that failed before its first answer as its own `Error` variant, which `Following::run` waits out like `NoSource`; encoding failures stay terminal. Adds one public enum variant.
  - Wait on every ladder failure - any `Transcoder::run` error logs and waits for the next source identity, as `play` does; no API change, but a broken encoder no longer ends the command.
