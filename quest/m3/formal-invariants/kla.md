# [S] moq's model checks run on kla

## Goal

Every `kio::model` check in this repository runs on `kla`, the model
checker in kixel-ai/rust2, taken from crates.io as a dev-dependency, leaving
`kio`'s public `model` feature untouched so this migration stays strictly
internal (`m1` after `0.22.0`). One checker then serves safety (`kla::check`,
`kla::find`) and liveness (`kla::live`, with weak and strong fairness and lasso
counterexamples), so the TLA+ models under `rs/moq-net/verify/` can retire
without TLC in patch-safe `m1` work. Non-goal: porting those models (which the
quests requiring this one own), deprecating `kio::model` (schedule separately if
desired), or removing `kio`'s published `model` feature (which
[kio-drop-model](/quest/m3/kio-drop-model.md) owns during `phase = "api"`).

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

Superseded 2026-12-04 (during review of the milestone alignment plan): ✅ split
dropping `kio`'s published `model` feature out into
[kio-drop-model](/quest/m3/kio-drop-model.md) (which sorts into `m3` breaking)
and keep this quest strictly test-only with zero public API impact (no
`#[deprecated]` attribute on `kio::model`), so `kla.md` and every verification
quest requiring it sort cleanly into `m1` internal during `phase = "additive"`
(rejected: keeping the breaking feature removal or a public deprecation here,
which pulls dependent verification quests into `m2` or `m3`).

Agent: quests that check liveness require this one instead of the deleted
quest and write their safety checks on `kla` too, so nothing is ported
twice (the issue's "safety stays on `kio::model`" predates the pick).

- Take only the test-migration work here (leaving the `kio` feature deletion in
  [moq-dev/moq#10047](https://github.com/moq-dev/moq/pull/10047) to
  [kio-drop-model](/quest/m3/kio-drop-model.md)). Drop `#10047`'s quest edits,
  which this plan supersedes: they moved the liveness quest to rust2, gave each
  dependent a `kixel-ai/rust2:` wait, and planned `kla` as a git dependency,
  where this takes it by crates.io version.
- Port every `kio::model` user across `rs/` (including `rs/moq-net`'s
  `src/model/spans_model.rs` and `src/lite/bounds_tests.rs`, plus any later
  additions found via `rg 'kio::model|"model"' rs`) to `kla` as a dev-dependency
  and regenerate `nix/Cargo.nix`. `kla` keeps `kio::model`'s names (`Machine`,
  `Explore`, `Disabled`, `check`, `find`), so the port is mostly paths.
- Leave `rs/kio/src/model.rs`, `kio`'s `model` Cargo feature, and `kio`'s
  public API untouched here (no `#[deprecated]` warning that would classify this
  as an additive public API change). Because `kio`'s public surface is unchanged,
  `just api-diff --deny` passes during `phase = "additive"`, `kio` stays on
  `0.7.x` (avoiding a `no-cargo-patch` block), and this quest plus every
  `formal-invariants` child sorts cleanly into `m1` internal after the `0.22.0`
  cut.
- Repoint the quests that still name `kio::model` (`rg -l 'kio::model'
  quest`, the lite-07 wire-invariant quests among them) at `kla`.

Public API: none (`kio`'s `model` feature stays intact until [kio-drop-model](/quest/m3/kio-drop-model.md)). Wire: none.

## Waiting

- kixel-ai/rust2: `kla` is published on crates.io. Check with
  `cargo info kla`.

## Related

- [Drop kio's deprecated model feature](/quest/m3/kio-drop-model.md) - removes `rs/kio/src/model.rs` and `kio`'s `model` feature in `kio` 0.8 during `phase = "api"` and closes [#10155](https://github.com/moq-dev/moq/issues/10155)
