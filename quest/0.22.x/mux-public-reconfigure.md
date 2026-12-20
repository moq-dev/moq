# [S] Expose container::Producer::reconfigure publicly in moq-mux

## Goal

Expose `container::Producer::reconfigure` publicly in `rs/moq-mux` on hang video producers (and add matching audio symmetry) so out-of-crate codec importers can rotate renditions to a fresh successor track on decoder identity change while preserving catalog track numbering and measured group interval.

## Plan

Decided 2026-12-18 (maintainer, `/quest-import` of [#12517](https://github.com/moq-dev/moq/issues/12517)):

- ✅ Expose `container::Producer::reconfigure` publicly (rejected: adding a new higher-level generic whole-frame video importer; keeping `reconfigure` internal).

Context: `Producer<crate::catalog::hang::Wire, hang::catalog::VideoConfig>::reconfigure` (`rs/moq-mux/src/container/producer.rs:605`) is currently `pub(crate)`, while `catalog::hang::Wire` is already public (`rs/moq-mux/src/catalog/hang/mod.rs:15`). `hang::catalog::AudioConfig::same_identity` (`rs/hang/src/catalog/audio/mod.rs:255`) already exists and `catalog::tracks` enforces `Error::IdentityChanged` on audio config changes too (`rs/moq-mux/src/catalog/tracks.rs:445`).

Steps:

- Make `Producer<crate::catalog::hang::Wire, hang::catalog::VideoConfig>::reconfigure` `pub` in `rs/moq-mux/src/container/producer.rs`, and add matching `pub fn reconfigure(&mut self, config: hang::catalog::AudioConfig) -> crate::Result<()>` on `Producer<crate::catalog::hang::Wire, hang::catalog::AudioConfig>` for symmetry (sharing the rotation helper if cleanly factorable).
- Update rustdoc on `Producer::set` and `Producer::reconfigure` so callers encountering `Error::IdentityChanged` see `reconfigure` as the rotation path, and verify no `pub(crate)` types leak into the public signature.
- Add out-of-crate integration tests under `rs/moq-mux/tests/` exercising `reconfigure` on identity-changing video and audio configs (confirming `<base>/<n>` track numbering, inherited measured group interval, and clean FIN of the superseded track), and verify `just api-diff --deny --changed=origin/release rust`.

Public API: additive `container::Producer::reconfigure` on hang video and audio producers in `moq-mux`. Wire: none.

## Closes

- [#12517](https://github.com/moq-dev/moq/issues/12517)
