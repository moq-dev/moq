# [XS] Fix unused type parameter warning in kio::order::acquire under --release

## Goal

`kio` compiles with zero warnings under `--release` (`#[cfg(not(debug_assertions))]`) with `build.warnings` denied, restoring Nightly's `x11 / SHM and GetImage` job (`just x11-bench-ci`).

## Plan

Culprit: [moq-dev/moq#10993](https://github.com/moq-dev/moq/pull/10993) added the lock-order checker in `rs/kio/src/order.rs`.

Evidence from Nightly [49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014) (`c75d6e17d4`, `x11 / SHM and GetImage`):

```
warning: type parameter `T` goes unused in function definition
  --> rs/kio/src/order.rs:47:23
   |
47 |     pub(crate) fn acquire<T: ?Sized>(_: &Site) -> Held {
   |                          ^^^^^^^^^^^
   = note: `#[warn(clippy::extra_unused_type_parameters)]` on by default
error: `kio` (lib) generated 1 warning
error: warnings are denied by `build.warnings` configuration
```

In `rs/kio/src/order.rs:47`, the `#[cfg(not(debug_assertions))]` stub `acquire<T: ?Sized>` keeps `<T: ?Sized>` only to match the `#[cfg(debug_assertions)]` signature, triggering `clippy::extra_unused_type_parameters` under release builds. Either remove the unused type parameter from both variants (if `checked::acquire` can take a type name/id directly) or annotate the release stub with `#[expect(clippy::extra_unused_type_parameters, reason = "matches checked::acquire signature")]` (preferring deleting the parameter if callers stay simpler).

Reproduce with `cargo clippy --locked -p kio --release --all-targets -- -D warnings` and `cargo test --no-run -p moq-video --tests --features capture --no-default-features --release --locked`.

Public API: none. Wire: none.

## Related

- [Add diff-scoped cross-OS action smoke and ARM/release guards to main's merge queue](/quest/0.22.0/ci/queue-shift-left-guards.md) - catches future `--release` warning breaks pre-merge
