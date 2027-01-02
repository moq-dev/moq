# [M] Cut moq-dev/moq over to published moq-dev/kuic crates and npm packages

## Goal

Switch `moq-dev/moq` from its in-tree copies of `kio`, `kio-macros`, `moq-crypto`, `kongest`, `kuic-sock`, `kuic`, `qmux`, `js/clock`, `js/qmux`, and the duplicated `moq-tokio`/`moq-uring` QUIC/WebTransport driver code to the published crates and npm packages from `moq-dev/kuic`, after auditing `git log <PUBLISHED_IMPORT_SHA>..main` so zero post-import fixes are dropped, keeping every `moq-*` crate, binding, relay benchmark, and interop test green.

Non-goals: pruning CI hooks, benches, or migrated quest files in the same diff if doing so makes review unwieldy (the epic [README](/quest/0.24/extract-kuic-repo/README.md) finishes directory/CI/doc cleanup once the cutover lands, though removing moved crates from workspace `members` in this PR avoids `just api-diff` comparing stale copies against `moq-dev/kuic`'s releases).

## Plan

1. **Audit post-import commits before cutting over (no lost fixes)**:
   - Run `git log --oneline <PUBLISHED_IMPORT_SHA>..HEAD -- rs/kio rs/kongest rs/kuic rs/kuic-sock rs/moq-crypto rs/qmux rattle/qmux js/clock js/qmux vectors/protocol/qmux.json rs/moq-tokio/src/quic rs/moq-uring/src` (using the `PUBLISHED_IMPORT_SHA` recorded by [import-and-publish-kuic](/quest/0.24/extract-kuic-repo/import-and-publish-kuic.md)).
   - If any commit landed in `moq-dev/moq` after `PUBLISHED_IMPORT_SHA`, port it to `moq-dev/kuic` and publish a patch release before switching `moq-dev/moq` over so zero fixes are lost when `moq-dev/moq`'s copies are removed.
2. **Switch Rust workspace dependencies in root `Cargo.toml`**:
   - Remove the moved crates (`rs/kio`, `rs/kio/macros`, `rs/kongest`, `rs/kuic`, `rs/kuic-sock`, `rs/moq-crypto`, `rs/qmux`) from workspace `members` / `default-members` so `just api-diff` stops comparing stale in-tree copies against `moq-dev/kuic`'s newly published crates.io versions.
   - Replace `path = "rs/..."` entries for `kio`, `kio-macros`, `kongest`, `kuic`, `kuic-sock`, and `qmux` with published crates.io versions from `moq-dev/kuic`.
   - Replace `moq-crypto` across the workspace (`moq-archive`, `moq-auth`, `moq-hls`, `moq-tokio`, `moq-uring`, `moq-webrtc`, etc.) with published `kuic-crypto` (keeping `MOQ_CONNECT_TLS_*` / `MOQ_LISTEN_TLS_*` CLI structs in `moq-tokio`).
   - Add published `kuic-tokio`, `kuic-uring`, and `web-transport-kuic` to `[workspace.dependencies]`.
3. **Rewire `rs/moq-tokio` and `rs/moq-uring` onto `kuic-tokio`, `kuic-uring`, and `web-transport-kuic`**:
   - Replace `rs/moq-tokio/src/quic/{driver,web}` with imports of `kuic-tokio` and `web-transport-kuic`, keeping only `moq-tokio`'s `moq-net`/`kixel-net` transport adapter, CLI config (`--quic-*`), and `connect`/`listen` helpers.
   - Replace `rs/moq-uring/src/{worker,udp,quic,timer,park,clock}` with `kuic-uring`, keeping only the thin `moq-net` / `moq-relay` adapter (or folding that adapter directly into `moq-relay` if `moq-uring` has no other callers).
4. **Switch JS workspace from in-tree `js/clock` and `js/qmux` to published `@moq/clock` and `@moq/qmux`**:
   - Remove `js/clock` and `js/qmux` from root `package.json` workspaces, replace `workspace:*` / `workspace:^` references to `@moq/clock` and `@moq/qmux` across `js/` with the published npm versions from `moq-dev/kuic`, and refresh `bun.lock`.
5. **Verify**:
   - Regenerate `rs/workspace-hack` (`just rs hakari`) and standalone locks (`just rs standalone-locks`).
   - Run `just test interop --changed origin/main`, `just rs check`, `just js check`, `just js test`, and `just ci`.
   - Verify `cargo tree` has zero path dependencies back into moved crates and zero unintended C crypto dependencies (`ring` / `aws-lc-rs`).

Public API: breaking in `0.24` (`moq-crypto` replaced by `kuic-crypto`, `moq-tokio`/`moq-uring` re-export or wrap `kuic-*` types). Wire: none.

## Required

- [Rename moq-dev/web-transport to moq-dev/kuic, import stack, and publish initial releases](/quest/0.24/extract-kuic-repo/import-and-publish-kuic.md) - publishes the `moq-dev/kuic` crates and `@moq/qmux` that this cutover consumes

## Related

- [moq-dev/web-transport#752](https://github.com/moq-dev/web-transport/issues/752) - upstream crate import and publication
- [moq-dev/web-transport#753](https://github.com/moq-dev/web-transport/issues/753) - upstream `kuic-tokio` and `kuic-uring`
- [moq-dev/web-transport#754](https://github.com/moq-dev/web-transport/issues/754) - upstream `web-transport-kuic`
