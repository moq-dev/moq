# [XS] Replace deprecated Atomic::fetch_update calls for Rust 1.99 while keeping MSRV 1.91

## Goal

Replace all 16 `Atomic*::fetch_update` call sites across `libmoq`, `moq-audio`, `moq-bench`, `moq-mux`, and `moq-net` with hand-rolled `compare_exchange_weak` loops matching `rs/kio/src/lib.rs`, and ban `Atomic*::fetch_update` in Clippy config so new calls cannot sneak in on the `1.98.1` build toolchain, unblocking downstream workspaces consuming `moq/rs/*` as path dependencies on Rust 1.99 with `CARGO_BUILD_WARNINGS=deny` while preserving the workspace's `1.91` MSRV floor.

Non-goals: raising the workspace MSRV to `1.95`/`1.96` (tracked in [rust-1-96-msrv](/quest/0.22.x/rust-1-96-msrv.md)) or adopting `Atomic*::try_update` before that MSRV bump lands.

## Plan

`std::sync::atomic::Atomic*::fetch_update` is deprecated in Rust 1.99 in favor of `try_update`, which was stabilized in Rust 1.95 and cannot be called under `moq`'s workspace `rust-version = "1.91"` (`Cargo.toml:75`). `rs/kio/src/lib.rs:175-189` already established the repository pattern for this exact constraint: a hand-rolled `compare_exchange_weak` loop.

Call sites to replace (16 total across 5 crates):
- `rs/moq-net/src/model/cache.rs` (6 sites: lines 419, 1932, 2407, 2876, 3007, 3054)
- `rs/moq-net/src/model/frame.rs` (line 447)
- `rs/moq-net/src/model/group/content.rs` (line 153)
- `rs/moq-net/src/session.rs` (line 1423)
- `rs/moq-net/src/transport/boxed.rs` (line 201)
- `rs/moq-net/src/lite/test_transport.rs` (line 1369)
- `rs/moq-audio/src/bus.rs` (2 sites: lines 1566, 1617)
- `rs/moq-mux/src/container/ts/import.rs` (line 2199)
- `rs/libmoq/src/id.rs` (line 45)
- `rs/moq-bench/src/connection.rs` (line 580)

Steps:
- Replace every `fetch_update(set_order, fetch_order, f)` call with an equivalent `load(fetch_order)` + `while` / `loop` + `compare_exchange_weak(current, next, set_order, fetch_order)` preserving exact success/failure `Ordering` and early-return semantics when `f` returns `None`.
- Add `disallowed-methods` entries for `Atomic*::fetch_update` to `clippy.toml` (and `rs/kio/clippy.toml` / `rs/moq-webrtc/clippy.toml`, since per-crate `clippy.toml` overrides the root config) so the `1.98.1` CI toolchain rejects new `fetch_update` calls, and drop the stale `"Keep fetch_update while MSRV is 1.91"` clause in `quest/0.22.x/audit-code.md`.
- Confirm zero `fetch_update` call sites remain under `rs/` (excluding comments), and verify MSRV (`1.91`) compatibility alongside affected crate tests (`just check`).

Public API: none. Wire: none.

## Closes

- [#11262](https://github.com/moq-dev/moq/issues/11262)

## Related

- [Raise workspace MSRV to Rust 1.96 and adopt useful 1.92 to 1.96 features](/quest/0.22.x/rust-1-96-msrv.md) - once `1.96` is the floor, these CAS loops can optionally adopt `try_update` (and remove the `clippy.toml` ban once 1.99 deprecates `fetch_update` natively)
