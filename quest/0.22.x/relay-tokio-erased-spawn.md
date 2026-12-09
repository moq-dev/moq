# [S] Route moq-relay and moq-tokio tokio::spawn through an erased helper and box Cluster::supervise_remote

## Goal

Route `moq-relay` and `moq-tokio`'s non-hot-path `tokio::spawn` / `JoinSet::spawn` sites (~195 sites across both crates) through an internal `#[inline(never)]` boxed spawn helper and box `Cluster::supervise_remote`'s deep future chain, cutting `tokio::task`/`loom`/`catch_unwind` LLVM IR and build CPU with before/after measurements.

Non-goals: introducing dev-only type-erased `DevBTreeMap`/`DevHashMap` containers (dropped: breaks dev/release test fidelity across Miri, proptest, and sim), changing any public `pub async fn` signature, or adding a `kio::spawn` API.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11224](https://github.com/moq-dev/moq/issues/11224)): ✅ plan the narrowed, internal-only scope in `0.22.x` (erased `tokio::spawn` helper + boxing `Cluster::supervise_remote`), explicitly dropping dev-only `DevBTreeMap`/`DevHashMap` and public `pub async fn` signature breaks (rejected: full scope with `DevBTreeMap`/`DevHashMap` in `0.24`; closing).

- Measure baseline compile CPU (`cargo build -p moq-relay` and `cargo test --no-run -p moq-relay -p moq-tokio`, plus `-Zdump-mono-stats` or `cargo-llvm-lines` if helpful) before making changes.
- Add a crate-internal erased spawn helper generic only over output type (for example `#[inline(never)] pub(crate) fn spawn<T: Send + 'static>(fut: Pin<Box<dyn Future<Output = T> + Send + 'static>>) -> tokio::task::JoinHandle<T>` and matching `JoinSet` helper, or a unit `()` helper with typed-output sites such as `JoinHandle<std::convert::Infallible>` at `rs/moq-tokio/src/server.rs:944,1112,1153` and typed `JoinSet`s explicitly exempted) in `moq-tokio` and `moq-relay`, and migrate eligible `tokio::spawn` / `JoinSet::spawn` sites (connection/listener setup, auth refresh, web/websocket, tests) so `tokio::task`/`loom`/`std::panic::catch_unwind` is monomorphized per output type rather than per future type.
- Box `Cluster::supervise_remote` -> `Dialers::supervise` -> `run_remote` -> `run_remote_once` (`rs/moq-relay/src/cluster.rs:834,1703,2705-2774`) so nightly rustc's `recursion_depth_exceeding_limit` warning no longer fires on `moq-relay`, and consider adding `moq-relay` to `sh/rs/send-depth.sh:41-43`.
- Measure after-edit compile CPU and record the before/after numbers in `## Validation`; verify `just check` and `just api-diff --deny rust`.

Public API: none. Wire: none.

## Closes

- [#11224](https://github.com/moq-dev/moq/issues/11224)

## Related

- [Debug moq-relay fits Windows's 1 MiB main stack](/quest/0.22.0/relay-windows-main-stack.md) - also boxes oversized `moq-relay` debug futures
- [Cut just check Rust CPU](/quest/0.22.x/cut-just-check-rust-cpu.md) - sibling Rust compile-CPU reductions
- [Spawn audit](/quest/m3/spawn-audit.md) - removes unnecessary library spawns over time
