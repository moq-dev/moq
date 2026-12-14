# [L] Feature-gate unsafe model storage behind default = ["unsafe"] and test both paths natively

## Goal

Gate `kio::log` (`crossbeam-epoch`), `moq-net`'s raw frame `Segment`/`Filled`, and `kixel-net`'s inline `Path` UTF-8 shortcut behind a `default = ["unsafe"]` Cargo feature across `kio`, `kixel-net`, and `moq-net`, supply pure-safe implementations with matching API, `Send`/`Sync` bounds, admission accounting, and observable behavior when built with `--no-default-features`, and run both builds plus a native differential suite in CI.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import`, refining [kixel-ai/rust2#1625](https://github.com/kixel-ai/rust2/pull/1625#issuecomment-7645486077)): ✅ name the Cargo feature `"unsafe"` and enable it by default (`default = ["unsafe"]`) on `kio`, `kixel-net`, and `moq-net`, forwarding `moq-net/unsafe` -> `kio/unsafe` + `kixel-net/unsafe` and setting `default-features = false` on the internal workspace edges so `--no-default-features` selects pure-safe storage and drops `crossbeam-epoch` without altering normal native consumers (rejected: naming the feature `fast`; flipping to a non-additive opt-in `pure`/`generic` feature; declining safe storage in `moq`).

- `rs/kio`: put the existing Verus-proved lock-free `kio::log` and `dep:crossbeam-epoch` behind `feature = "unsafe"` (`default = ["unsafe"]`). With `unsafe` off, provide a safe `kio::log` implementation (e.g. `Mutex`/`RwLock` + `VecDeque<Arc<T>>`) preserving `Writer<T>`/`Reader<T>` `Send + Sync`, held-read-across-eviction, immediate removal from new lookups on eviction with eventual exactly-once destruction once all held reads release the entry, `HEAP`/`SEGMENT_HEAP`/`heap()` admission accounting, and identical observable behavior. Keep existing Verus proofs and benchmarks intact under default features.
- `rs/moq-net`: put `model::frame::{Segment, Filled}` raw-pointer storage behind `feature = "unsafe"` (`default = ["unsafe"]`, forwarding `kio/unsafe` and `kixel-net/unsafe`). With `unsafe` off, provide a safe implementation preserving retained frame slices across growth, overlapping writes, sealing, errors, and wakeups. Gate `crossbeam_epoch::pin()` probes in `rs/moq-net/src/model/track/test.rs` and `rs/moq-net/benches/backing.rs` to `cfg(feature = "unsafe")`.
- `rs/kixel-net`: put `Path`'s `from_utf8_unchecked` (`rs/kixel-net/src/path/mod.rs`) behind `feature = "unsafe"` (`default = ["unsafe"]`, forwarding `kio/unsafe`), keeping inline storage with checked UTF-8 when `unsafe` is off. Audit reached lock and channel auto-trait impls so the safe build contains no `unsafe` shortcuts and no translation-only `cfg`.
- Workspace feature graph & CI: set `default-features = false` on the workspace `kio` dependency (`Cargo.toml`) and on every internal edge in the safe graph (`kixel-net`, `moq-net`, self and dev-dependencies), forwarding `unsafe` explicitly where needed; verify resolved features with `cargo tree` in both default and `--no-default-features` builds (confirming `crossbeam-epoch` and `unsafe` are absent from the safe graph). Run `kio`, `kixel-net`, and `moq-net` test suites both ways in native CI and add a differential test comparing identical scripted traces across builds (held reads across eviction, fresh lookups, refill, writer drop, eventual exactly-once destruction, heap charges and cache admission, retained frame slices across growth, overlapping writes, sealing, errors, wakeups, and inline/non-ASCII paths) without depending on epoch collector scheduling.
- Link the landed revision and both native CI runs on [kixel-ai/rust2#1625](https://github.com/kixel-ai/rust2/pull/1625).

Public API: additive (default-on `"unsafe"` Cargo feature on `kio`, `kixel-net`, and `moq-net`). Wire: none.

## Closes

- [#11389](https://github.com/moq-dev/moq/issues/11389)
