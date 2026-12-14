# [S] Clean up kixel-net extraction regressions, verify paths, and leaked helpers

## Goal

Restore Nightly TSan coverage for `kixel-net`, remove the leaked `Path::rejoin` helper from `moq_net::Path` before `moq-net 0.22.2` cuts and hide `kixel-net`'s protocol-only helpers, update release lists and docs, relocate `verify/{route-algebra,warm}` under `rs/kixel-net/verify/`, restore the `Goaway::timeout` local-deadline caveat, and drop `#[non_exhaustive]` from `kixel-net`'s internal route and `goaway::Error` types.

Non-goals: removing `#[non_exhaustive]` from `kixel_net::path::Error`, `InvalidPrefix`, or `InvalidIdentity` (which `moq-net` publicly re-exports), or editing the retired `0.22.0` cut quest.

## Plan

Culprit PR: [moq-dev/moq#11083](https://github.com/moq-dev/moq/pull/11083) (`d8b4210f43`, `feat(kixel-net): extract foundation primitives and sans-IO router from moq-net`).

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11177](https://github.com/moq-dev/moq/issues/11177)): ✅ fix in `0.22.0` so Nightly TSan is restored immediately and `Path::rejoin` is removed from `moq_net::Path` before `moq-net 0.22.2` publishes.

1. **Restore Nightly TSan (`sh/rs/tsan.sh:22`)**: Add `-p kixel-net` alongside `-p kio -p moq-net`.
2. **Release lists and docs**: Add `kixel-net` to `RELEASE.md:36` (own-version list, matching `version.json:5`), `quest/0.22.0/crates-trusted-publisher.md:40-44`, `doc/lib/rs/index.md:39-64`, and `doc/setup/repository.md:18-36`.
3. **Relocate route verification models**: Move `rs/moq-net/verify/{route-algebra,warm}` to `rs/kixel-net/verify/{route-algebra,warm}` and update all references across `README.md`, `*.agda`, `WarmSettle.tla`, `.agents/skills/verify-warm/SKILL.md`, `rs/kixel-net/src/route/tests/algebra.rs`, `nix/route-proof.nix`, any `justfile` recipes, `quest/0.22.x/route-algebra-rust-proof.md`, and `quest/0.22.0/formal-invariants/moq-net-reconnect-warm.md`.
4. **Restore `Goaway::timeout` caveat (`rs/kixel-net/src/goaway.rs:80-103`)**: Note in doc comments on `Goaway::with_timeout` and `Goaway::timeout` that not every wire carries a timeout (`moq-lite` enforces it locally only).
5. **Narrow leaked protocol-only helpers**: Move `Path::rejoin` (`rs/kixel-net/src/path/mod.rs:455`, currently leaked onto `moq_net::Path` via `pub use`), `path::Rooted`, and `path::convert` into `rs/moq-net` as `pub(crate)` helpers (deleting them from `kixel-net`), and hide `kixel_net::identity::{minted, decoded}` (`rs/kixel-net/src/identity.rs:60,71`) behind `#[doc(hidden)]` (or a `#[doc(hidden)]` internal module).
6. **Drop internal `#[non_exhaustive]`**: Remove `#[non_exhaustive]` from `kixel_net::goaway::Error` (`rs/kixel-net/src/goaway.rs:24`) and `kixel_net::route` types (`mod.rs:120,134,154`, `route::Error`, `node.rs:102,131,135,147`: `Served`, `Output`, `Gone`, `Via`), deleting the resulting wildcard `_ =>` arms in `rs/moq-net/src/{goaway.rs,route.rs,lite/subscriber/routed.rs,lite/publisher.rs,fuzz/mesh.rs}`. Keep `#[non_exhaustive]` on `path::Error`, `InvalidPrefix`, and `InvalidIdentity`.
- Verify `just check`, `just test route-proof`, `just api-diff --deny rust`, and `sh/rs/tsan.sh`.

Public API: removes unreleased `Path::rejoin` from `moq_net::Path` (added post-`0.22.1` by `#11083`) and narrows unpublished `kixel-net 0.1.0` (exempt in `version.json`); zero break against published `0.22.x`. Wire: none.

## Closes

- [#11177](https://github.com/moq-dev/moq/issues/11177)

## Related

- [Type kixel-net NodeName.relay and router Id as NodeId](/quest/0.22.x/kixel-net-route-node-id.md) - also updates route-algebra Agda vectors
- [Route algebra Rust proof](/quest/0.22.x/route-algebra-rust-proof.md) - references `verify/route-algebra`
- [Formal invariants for moq-net reconnect and warm](/quest/0.22.0/formal-invariants/moq-net-reconnect-warm.md) - references `verify/warm`
