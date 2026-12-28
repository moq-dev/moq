# [S] Decouple qmux from moq-net via kixel-net::bandwidth and remove kuic cfg(any()) hack

## Goal

`qmux` (`0.9.0`) depends only on `kixel-net`, `kuic`, and `kio` with zero dependency on `moq-net`, eliminating the inverted `qmux -> moq-net -> moq-tokio -> qmux` layering and keeping `qmux` out of `moq-net` rebuilds; `kixel-net` (`0.2.0`) owns the media-agnostic `bandwidth::{Cap, Limit}` types (re-exported by `moq-net::bandwidth`); and `kuic` (`0.2.0`) deletes the dead `cfg(any())` `moq-net` dependency hack in `rs/kuic/Cargo.toml`.

Non-goals: changing `qmux` wire framing or moving MoQ-specific `bandwidth::Allocator` / `Reservation` out of `moq-net`.

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ move `bandwidth::{Cap, Limit}` down into `kixel-net 0.2.0` (re-exporting in `moq-net::bandwidth`), switch `qmux 0.9.0` to depend on `kixel-net` + `kuic` + `kio` only (dropping `moq-net` entirely), and delete `rs/kuic/Cargo.toml`'s `cfg(any())` `moq-net` hack in `kuic 0.2.0` (rejected: leaving `qmux` coupled to `moq-net` for two plain rate types; keeping `cfg(any())` in `kuic`).

Steps:

1. **Move `Cap` and `Limit` to `kixel-net` (`rs/kixel-net/src/bandwidth.rs`, `rs/moq-net/src/model/bandwidth.rs`)**:
   - Move `bandwidth::{Cap, Limit}` (and their unit tests/helpers) from `rs/moq-net/src/model/bandwidth.rs` into `rs/kixel-net/src/bandwidth.rs` (exported as `kixel_net::bandwidth::{Cap, Limit}`).
   - Re-export `pub use kixel_net::bandwidth::{Cap, Limit};` from `moq_net::bandwidth` so existing `moq-net` callers keep working identically.
2. **Drop `moq-net` from `qmux` (`rs/qmux/Cargo.toml`, `rs/qmux/src/`)**:
   - Replace `qmux`'s `moq-net` dependency with `kixel-net` (taking `kixel_net::bandwidth::{Cap, Limit}`, `kixel_net::transport`, and `kixel_net::varint` directly instead of through `moq-net`).
   - Update `qmux` public signatures that exposed `moq_net::bandwidth::{Cap, Limit}` or `moq_net::varint::VarInt` (same underlying types once re-exported from `kixel-net`).
   - Verify `cargo tree -p qmux -e normal` contains zero `moq-net` dependency.
3. **Delete `kuic`'s `cfg(any())` `moq-net` hack (`rs/kuic/Cargo.toml`)**:
   - Remove the `[target.'cfg(any())'.dependencies] moq-net = ...` entry at `rs/kuic/Cargo.toml:94` (and any corresponding `rs/Cargo.nix` / `rs/workspace-hack` entry).
4. **Regenerate lockfiles and verify**:
   - Update `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`.
   - Run `just check`, `just rs features`, and `just api-diff`. Mark the PR title with `!` and document the `qmux` dependency/type move under `## Impact`.

Public API: breaking in `qmux 0.9.0` (drops `moq-net` dependency in favor of `kixel-net`); additive `kixel_net::bandwidth::{Cap, Limit}` in `kixel-net 0.2.0` (re-exported unchanged by `moq-net::bandwidth`). Wire: none.

## Related

- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/0.23/moq-wire-crate.md) - runs cleanly with `qmux` already decoupled from `moq-net`
