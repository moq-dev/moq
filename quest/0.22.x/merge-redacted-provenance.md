# [S] Return redacting provenance from moq-tokio merges

## Goal

`moq_tokio::cli::Merge::apply` returns a provenance type whose `Debug` prints no
resolved value, so no binary that stores merge provenance in a traced config can
leak `?jwt=` URLs or connection tokens. moq-relay and moq-bench drop their
private `Origins` wrappers for it.

## Plan

Found in review of https://github.com/moq-dev/moq/pull/11611: moq-relay
(`rs/moq-relay/src/config.rs`) and moq-bench (`rs/moq-bench/src/config.rs`)
each wrap `usage_rs::config::Resolved` in an identical private `Origins`
newtype with an opaque `Debug`. Move that newtype next to `Merge`, expose only
`origin_key`-style provenance lookup, and have `apply` return it. Wait for
`phase = "breaking"` because callers can name the released `Resolved` type
or read values the wrapper would hide.

## Waiting

- Maintainer: In the next breaking phase, should `moq_tokio::cli::Merge::apply` return a redacting provenance type in place of `Resolved`?
  - Add it (Recommended) - one redacting type replaces a copy in every binary, and a new binary cannot forget it
  - Keep per-binary wrappers - no new public API, at the cost of each binary remembering to wrap
