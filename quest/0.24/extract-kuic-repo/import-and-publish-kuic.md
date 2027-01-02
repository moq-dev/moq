# [M] Rename moq-dev/web-transport to moq-dev/kuic, import stack, and publish initial releases

## Goal

Complete the `moq-dev/web-transport` -> `moq-dev/kuic` rename, import all decoupled transport crates, `rattle/qmux`, `js/clock`, `js/qmux`, proofs, fuzzers, and benchmarks from a recorded `moq-dev/moq` commit SHA, switch `web-transport` router/FFI/Node onto `web-transport-kuic` + `kuic-crypto`, and publish crates.io and npm releases from `moq-dev/kuic` so `moq-dev/moq` can switch over in [cutover-moq-to-published-kuic](/quest/0.24/extract-kuic-repo/cutover-moq-to-published-kuic.md).

Non-goals: deleting the old crates from `moq-dev/moq` yet (handled after cutover); dropping third-party `web-transport-{quinn,noq,quiche,iroh}` adapters in `moq-dev/kuic`.

## Plan

Once the maintainer completes the GitHub rename and publishing setup below, execute the cross-repo PRs in `moq-dev/kuic` tracked by:

1. [moq-dev/web-transport#752](https://github.com/moq-dev/web-transport/issues/752):
   - Record the exact `moq-dev/moq` `main` commit SHA being imported (`IMPORT_SHA`) before copying files.
   - Update repository URLs, `flake.nix` (adding `snek` for self-contained `rattle/qmux`), `justfile`, CI workflows, and release config for the renamed `moq-dev/kuic` repo.
   - Import `rs/kio` (+ `rs/kio/macros`, `rs/kio/verify`), `js/clock` (`@moq/clock`), `rs/kuic-crypto` (from `rs/moq-crypto`), `rs/kongest` (+ `rs/kongest/verify`, `bench/cc-sim`), `rs/kuic-sock` (+ `fuzz`), `rs/kuic` (+ `fuzz`, `benches`, `bench/kuic`, `sh/rs/frame-drop.sh`, `KUIC_TEST_MAX_PATHS=4` CI rerun, and upstream `vendor-sync/{quinn,scream}` tracking), self-contained `rattle/qmux` (`deps = []`), `rs/qmux`, `js/qmux`, and `vectors/protocol/qmux.json`.
   - Delete the dead v0.7 `rs/qmux`, `js/qmux`, and `js/web-socket-stream` copies from `moq-dev/kuic`.
2. [moq-dev/web-transport#753](https://github.com/moq-dev/web-transport/issues/753):
   - Import and publish minimal general-purpose `rs/kuic-tokio` and `rs/kuic-uring` built on `kuic-crypto`, keeping `kuic` sans-IO.
3. [moq-dev/web-transport#754](https://github.com/moq-dev/web-transport/issues/754):
   - Add `rs/web-transport-kuic` (implementing `web-transport-trait`, built on `kuic-tokio` + `kuic-crypto`).
   - Switch `rs/web-transport` (router), `rs/web-transport-ffi` (Python/Kotlin/Swift), and `rs/web-transport-node` (`@moq/web-transport`) from `web-transport-quinn` to `web-transport-kuic` + `kuic-crypto`, keeping `web-transport-{quinn,noq,quiche,iroh}` as optional workspace crates.
   - Verify Rust, Python, Kotlin/JVM, Swift, Node, and browser WASM runtime tests plus pure-Rust `rind` dependency trees.
4. **Publish initial releases and freeze `moq-dev/moq` copies**:
   - Before publishing, check `git log --oneline <IMPORT_SHA>..origin/main -- rs/kio rs/kongest rs/kuic rs/kuic-sock rs/moq-crypto rs/qmux rattle/qmux js/clock js/qmux vectors/protocol/qmux.json rs/moq-tokio/src/quic rs/moq-uring/src` in `moq-dev/moq` and port any commits that landed since `IMPORT_SHA` so `moq-dev/kuic` matches `moq-dev/moq` `main` at publication time (`PUBLISHED_IMPORT_SHA`).
   - Publish `kio`, `kio-macros`, `kuic-crypto`, `kongest`, `kuic-sock`, `kuic`, `kuic-tokio`, `kuic-uring`, `web-transport-kuic`, and `qmux` to crates.io, and `@moq/clock` + `@moq/qmux` to npm.
   - Verify every published crate/package resolves cleanly from crates.io/npm with `repository = "https://github.com/moq-dev/kuic"`.
   - Delete this quest in `moq-dev/moq`, recording `PUBLISHED_IMPORT_SHA` and the published versions directly in [cutover-moq-to-published-kuic](/quest/0.24/extract-kuic-repo/cutover-moq-to-published-kuic.md), and run [cutover-moq-to-published-kuic](/quest/0.24/extract-kuic-repo/cutover-moq-to-published-kuic.md) immediately so the window where `moq-dev/moq` still holds old in-tree copies (and `just api-diff` compares them against `moq-dev/kuic`'s published releases) stays minimal. From `PUBLISHED_IMPORT_SHA` onward, freeze those in-tree paths in `moq-dev/moq` (route any urgent fix through `moq-dev/kuic` first).

Public API: initial releases of `kuic-crypto`, `kuic-tokio`, `kuic-uring`, and `web-transport-kuic` plus new releases of moved crates and `@moq/clock` + `@moq/qmux` from `moq-dev/kuic`. Wire: none.

## Waiting

- Maintainer (action): rename `moq-dev/web-transport` to `moq-dev/kuic` on GitHub (preserving stars, forks, and URL redirects), update `repo-settings` in `dotfiles` (`moq-dev/web-transport` -> `moq-dev/kuic`), and ensure `moq-dev/kuic`'s crates.io and npm publish credentials have permission to publish the moved/new packages (`kio`, `kio-macros`, `kuic-crypto`, `kongest`, `kuic-sock`, `kuic`, `kuic-tokio`, `kuic-uring`, `web-transport-kuic`, `qmux`, `@moq/clock`, `@moq/qmux`). Verify with `gh repo view moq-dev/kuic --json name,url`.

## Required

- [Decouple moq-crypto and qmux from moq-specific dependencies](/quest/0.24/extract-kuic-repo/decouple-crypto-and-qmux.md) - ensures `moq-crypto` and `qmux` are clean before import
- [Decouple Tokio and io_uring QUIC/WebTransport drivers from moq-tokio and moq-uring](/quest/0.24/extract-kuic-repo/decouple-tokio-and-uring-drivers.md) - ensures `kuic-tokio`, `kuic-uring`, and `web-transport-kuic` are clean before import

## Related

- [moq-dev/web-transport#752](https://github.com/moq-dev/web-transport/issues/752) - rename and crate import
- [moq-dev/web-transport#753](https://github.com/moq-dev/web-transport/issues/753) - `kuic-tokio` and `kuic-uring`
- [moq-dev/web-transport#754](https://github.com/moq-dev/web-transport/issues/754) - `web-transport-kuic` and router/FFI/Node switch
