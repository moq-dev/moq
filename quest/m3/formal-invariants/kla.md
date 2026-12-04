# [S] moq's model checks run on kla, and kio drops its model checker

## Goal

Every `kio::model` check in this repository runs on `kla`, the model
checker in kixel-ai/rust2, taken from crates.io as a dev-dependency, and
`kio` drops `src/model.rs` and its `model` feature. One checker then serves
safety (`kla::check`, `kla::find`) and liveness (`kla::live`, with weak and
strong fairness and lasso counterexamples), so the TLA+ models under
`rs/moq-net/verify/` can retire without TLC. Non-goal: porting those models,
which the quests requiring this one own.

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[#10155](https://github.com/moq-dev/moq/issues/10155)): ✅ retire
`kio-model-liveness`, since `kla::live` already delivers the fairness-based
liveness checker it planned (rejected: building a second one inside
`kio::model`). ✅ Publish `kla` to crates.io, then this one quest moves every
`kio::model` check to `kla` and drops `kio`'s `model` feature (rejected:
copying `kla::live` into `kio::model`, which leaves two checkers to keep in
sync; keeping TLC as the liveness checker instead of moving to `kla`, which
reverses part of the 2026-11-28 decision to retire every Rust TLA+ model). A
public repository can't depend on an unpublished crate, hence the wait.
Each TLA+ check stays until the quest that owns its model lands equivalent
`kla` coverage (this one migrates only the existing `kio::model` checks), so
neither the publication wait nor this quest drops coverage.

Agent: quests that check liveness require this one instead of the deleted
quest and write their safety checks on `kla` too, so nothing is ported
twice (the issue's "safety stays on `kio::model`" predates the pick).

- Resume from [moq-dev/moq#10047](https://github.com/moq-dev/moq/pull/10047)
  (draft, branch `refactor/kio-model-to-kla`): it deletes `kio::model`, the
  `model` feature, and their docs, and regenerates `nix/Cargo.nix`. Drop its
  quest edits, which this plan supersedes: they moved the liveness quest to
  rust2, gave each dependent a `kixel-ai/rust2:` wait, and planned `kla` as a
  git dependency, where this takes it by crates.io version.
- Since that PR's base, two `kio::model` users landed in `rs/moq-net`:
  `src/model/spans_model.rs` and `src/lite/bounds_tests.rs`, with
  `rs/moq-net/Cargo.toml`'s `kio` dev-dependency enabling `model`. Port
  them, and any a later quest adds; `rg 'kio::model|"model"' rs` finds them.
  `kla` keeps `kio::model`'s names (`Machine`, `Explore`, `Disabled`,
  `check`, `find`), so the port is mostly paths.
- `kio` 0.7.0 shipped the `model` feature, so dropping it is breaking for
  `kio` (that PR's Impact says otherwise): its next release is 0.8, and the
  PR's Impact gives the migration (`kio::model::X` is `kla::X`, with `kla`
  as a dev-dependency). Update `rs/kio/README.md` and the `lib.rs`
  docs that name `kio::model`.
- Moved from m4 to m3 on 2026-12-04 alongside the rest of `formal-invariants`:
  it still waits on kixel-ai/rust2 publishing `kla` (and `no-cargo-patch`), and
  `kio` versions on its own, so its 0.8 ships with the first breaking release
  after it lands, not in a patch.
- Repoint the quests that still name `kio::model` (`rg -l 'kio::model'
  quest`, the lite-07 wire-invariant quests among them) at `kla`.

Public API: `kio` loses `model` (breaking, migration above). Wire: none.

## Waiting

- kixel-ai/rust2: `kla` is published on crates.io. Check with
  `cargo info kla`.

## Required

- [No Cargo patches](/quest/m3/no-cargo-patch.md) - until `kodecs-rtmp` stops depending on `kio` 0.7, the 0.8 bump this forces would stop the root `[patch]` matching and split the clock

## Closes

- [#10155](https://github.com/moq-dev/moq/issues/10155)
