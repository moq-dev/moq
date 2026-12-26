# [S] Make every Rust feature-matrix shard pass

## Goal

Every combination covered by `just rs features` passes on `main` with the
existing warning and rustdoc lints enabled. Keep the isolated, media, crate,
documentation, and test shards and their feature coverage intact while fixing
the source, test-selection, and dependency declarations that make a valid
combination fail.

## Plan

Imported 2026-12-26 from [#14249](https://github.com/moq-dev/moq/issues/14249).
The reproduction below was run on `main` at `6a0b4ef61e`, after #14229, #14272,
#14298, and #14300 landed.
Although Features is also exercised by release checks, this issue was found
while testing a pull request rather than by a release-check or Nightly report.
Keep this development-matrix maintenance quest in `0.22.0` under the tree's
test-harness rule. A later release-check or Nightly report for the same class
before this lands should move this quest to `0`.

- `just rs features isolated` still fails `just rs coroutines` in both
  `kixel-net` configurations. Remove or condition the unfulfilled
  `#[expect(dead_code)]` on `Load` at `rs/kixel-net/src/stream/switch.rs:353`
  without weakening the workspace lint policy, and replace the private
  `Limits::claims` rustdoc link at `rs/kixel-net/src/route/mod.rs:38` with a
  public or local reference.
- The same isolated shard still fails `just rs no-async` because
  `rs/moq-net/src/model/track/test.rs:62` defines an unused `session` helper.
  Scope or remove only that helper in the no-async test build. `Record::limit_gaps`
  at `rs/moq-net/src/model/record.rs:582` is used by record, lite publisher,
  and track tests, so preserve it and its coverage.
- `just rs features doc` passes on this `main`. The former private
  `Model::begin` reconnect-documentation failure no longer reproduces, so do
  not add an unrelated workaround or change the all-features documentation
  shard.
- `just rs features crates` still fails both `moq-cli` capture cells because
  `rs/justfile:294-295` filters for the removed `capture_window` test and
  nextest exits with no tests. Point both the `capture` and `capture,pipewire`
  cells at the current captured-window test (`a_captured_window_is_picked_or_named`)
  or an equivalent stable selector, keeping both cells.
- The same crate shard still fails `moq-hls` with `LowLatency` unresolved in
  `rs/moq-hls/src/export/tests.rs:3942` under `--no-default-features`.
  Import the crate-private playlist type from its defining module or otherwise
  make the existing test compile in this feature set without dropping the
  all-target test.
- With `cargo hakari disable`, `cargo check -p moq-archive --all-targets`
  still fails in `object_store` because `reqwest::tls` and its TLS builder
  methods are absent. Make `moq-archive`'s all-target dependency graph select
  an explicit TLS-capable `object_store` or `reqwest` feature set rather than
  relying on another crate's generated workspace-hack features, while keeping
  the normal library dependency as lightweight as its API permits.

Run each affected command while developing. Before the final check, reproduce
CI's dependency state with `cargo hakari disable && cargo update --workspace`
in a clean scratch tree, set `CI_STRICT=1`, and run the full `just rs features`
matrix there. Restore the generated workspace files afterwards, then repeat
the archive all-target check in that same disabled state. Do not remove a
matrix cell, turn a deny lint into an allow, or broaden a test filter until it
silently matches no tests.

Public API: none. Wire: none.

## Closes

- [#14249](https://github.com/moq-dev/moq/issues/14249)
