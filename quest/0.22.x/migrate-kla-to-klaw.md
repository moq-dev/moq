# [S] Migrate workspace model-checker dependency from kla to klaw 0.6.0

## Goal

Replace the workspace `kla = "0.4.0"` dev-dependency with `klaw = "0.6.0"` across `Cargo.toml`, `Cargo.lock`, `rs/Cargo.nix`, all 11 member crates, and repository docs/quest references, unblocking `klaw::History` adoption. Non-goals: porting `moq-net` models to `klaw::History` (owned by [net-klaw-history-models](/quest/0.22.x/net-klaw-history-models.md)) or changing public APIs or wire formats.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12619](https://github.com/moq-dev/moq/issues/12619)): ✅ dedicated migration quest ahead of [net-klaw-history-models](/quest/0.22.x/net-klaw-history-models.md) (rejected: folding the 11-crate rename into `net-klaw-history-models`).

- Switch `[workspace.dependencies]` in `Cargo.toml` from `kla = "0.4.0"` to `klaw = "0.6.0"` (keeping it test/dev-only), update `Cargo.lock`, and regenerate `rs/Cargo.nix` (`just rs cargo-nix`).
- Update member `Cargo.toml`s and `use kla::` imports across all 11 workspace crates (`kixel-net`, `kuic`, `moq-archive`, `moq-hls`, `moq-json`, `moq-net`, `moq-relay`, `moq-tokio`, `moq-uring`, `moq-webrtc`, `test-env`), adapting any API changes between `kla 0.4.0` and `klaw 0.6.0`.
- Update `AGENTS.md`, `rs/*/verify/README.md`, and active quest references where they refer to the `kla` crate name.
- Coordinate with open PR [moq-dev/moq#12617](https://github.com/moq-dev/moq/pull/12617), which adds a `kla` model (`cache_model`) in `moq-net` and will need its import updated if this lands first (or updated here if `#12617` merges first).
- Run `just ci` plus the ignored `kuic` receive-credit model searches (`cargo nextest run --locked --release -p kuic --lib --run-ignored only -E 'test(/^connection::streams::lease::model::/)'`, matching `rs/justfile:577`) to verify every model-checker test suite compiles and passes under `klaw 0.6.0`.

Public API: none (dev-dependency only). Wire: none.

## Closes

- [#12619](https://github.com/moq-dev/moq/issues/12619)

## Related

- [Check moq-net bounded histories once per candidate with klaw::History](/quest/0.22.x/net-klaw-history-models.md) - adopts `klaw::History` once this migration lands
- [Prove moq-net cache pool accounting and eviction invariants with Verus and kla](/quest/0.22.0/verify-net-cache-pool.md) - open PR [moq-dev/moq#12617](https://github.com/moq-dev/moq/pull/12617) adds a `kla` model in `moq-net`
