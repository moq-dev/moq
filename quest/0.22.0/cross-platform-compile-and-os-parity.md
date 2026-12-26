# [S] Fix cross-OS compile breaks and platform parity gaps across relay, uring, tokio, and qmux

## Goal

Fix five verified cross-OS and architecture bugs across the core Rust crates so `moq-relay` compiles on BSDs/Android/iOS, workspace builds succeed on 32-bit Linux (`armv7`/`i686`), `--features jemalloc` does not break Windows builds, Windows graceful shutdown handles console break/close/shutdown signals, and Android/iOS get native TCP pacing and delivery stats in `qmux`.

Non-goals: porting Linux-only `io_uring` or socket handoff (`rs/moq-relay/src/handoff.rs`) to non-Linux platforms, implementing a Windows Service Control Manager (`SERVICE_CONTROL_STOP`) handler, implementing Windows heap profiling for jemalloc, or changing Windows ACL permissions in `rs/moq-auth/src/fs.rs`.

## Plan

Verified state on `main`:
1. **`moq-relay` fails to compile on FreeBSD/OpenBSD/NetBSD/Android/iOS (`rs/moq-relay/src/cache/host.rs:8-99`, `rs/moq-relay/src/cache.rs:243`)**: `host::memory()` is implemented only under `#[cfg(target_os = "linux")]`, `#[cfg(target_os = "macos")]`, and `#[cfg(windows)]`, while `cache.rs:243` calls it unconditionally.
2. **`moq-uring` breaks workspace builds on 32-bit Linux (`rs/moq-uring/Cargo.toml:34,68`, `rs/moq-uring/src/lib.rs:48`, plus `src/bin/probe.rs`, `tests/`, `examples/`, and `benches/`)**: `rs/moq-relay/Cargo.toml:92`, `rs/moq-relay/build.rs:10-13`, `rs/moq-webrtc/Cargo.toml:74`, and `rs/moq-srt/Cargo.toml:68` all restrict `moq-uring` to the 5 64-bit Linux architectures where `io-uring` ships prebuilt kernel bindings (`x86_64`, `aarch64`, `riscv64`, `loongarch64`, `powerpc64`), whereas `moq-uring` gates its dependencies, library, binary, tests, examples, and benches only on `target_os = "linux"`. This fails workspace builds on 32-bit Linux (`armv7`, `i686`, `arm`).
3. **`--features jemalloc` fails to compile on Windows (`rs/moq-tokio/Cargo.toml:19,86-87`, `rs/moq-tokio/src/lib.rs:38-39`, `rs/moq-tokio/src/jemalloc.rs:48-50`, `rs/moq-relay/src/main.rs:7-9`, `rs/moq-relay/src/relay.rs:767-770,831-846`, `rs/moq-cli/src/main.rs:61-63,603-606`, `rs/moq-boy/src/main.rs:41-43,541-544`)**: `tikv-jemallocator` and `tikv-jemalloc-ctl` are unconditional dependencies under `jemalloc`, and `jemalloc.rs:48-50` unconditionally uses `tokio::signal::unix::Signal` / `SignalKind::user_defined1()`, breaking `--features jemalloc` and `--all-features` on Windows across `moq-tokio`, `moq-relay`, `moq-cli`, and `moq-boy`.
4. **Windows graceful shutdown ignores non-Ctrl-C console control events (`rs/moq-relay/src/shutdown.rs:75-130`)**: On Windows (`#[cfg(not(unix))]`), `Signals` listens only to `tokio::signal::windows::ctrl_c()`, missing `ctrl_break()`, `ctrl_close()`, and `ctrl_shutdown()` (console break, window close, and system shutdown), bypassing GOAWAY drain in both `moq-relay` and `moq-cli`.
5. **`qmux` disables TCP stats/pacing and doubles `SO_SNDBUF` bursts on Android and skips XNU stats on iOS (`rs/qmux/src/socket/native.rs:46,61,76,81,105-115`)**: `TCP_INFO`, `TCP_NOTSENT_LOWAT`, and Linux's doubled-`SO_SNDBUF` halving (`bytes.div_ceil(2)`) are gated on `target_os = "linux"` (excluding `target_os = "android"`, which runs the Linux kernel and therefore requests 2x the intended send-buffer burst!), and XNU `TCP_CONNECTION_INFO` is gated on `target_os = "macos"` (excluding `target_os = "ios"`).

Implementation:
- **`rs/moq-relay/src/cache/host.rs`**:
  - Broaden `linux` to `any(target_os = "linux", target_os = "android")` (`/proc/meminfo`) and `macos` to `target_vendor = "apple"` (shared XNU `hw.memsize` + `host_statistics64` for macOS and iOS).
  - Add a catch-all `io::ErrorKind::Unsupported` fallback for BSDs and other targets without host-memory inspection (avoiding hand-written `unsafe` BSD `sysctl`/`uvmexp` FFI code), and note in its doc/error message that such targets must set `cache.headroom = "none"`, an explicit byte `cache.pins`, and (if a byte cap is desired) an explicit byte `cache.capacity` with no percentages (`rs/moq-relay/src/cache.rs:187-190` calls `memory()` whenever headroom is enabled and `rs/moq-relay/src/size.rs:30` resolves percentages against `host::memory()`).
- **`rs/moq-uring/Cargo.toml`, `rs/moq-uring/build.rs`, `rs/moq-uring/src/lib.rs`, and crate targets (`src/bin/probe.rs`, `tests/`, `examples/`, `benches/`)**:
  - Gate `[target.'cfg(...)'.dependencies]` and `dev-dependencies` on `all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64", target_arch = "loongarch64", target_arch = "powerpc64"))` and add `rs/moq-uring/build.rs` emitting `cfg(uring)` (mirroring `rs/moq-relay/build.rs:10-13`).
  - Gate `src/lib.rs`, `src/bin/probe.rs`, `tests/allocations.rs`, `tests/integration/main.rs`, `examples/fuzz-seeds.rs`, and all `benches/*.rs` on `cfg(uring)`. Keep `src/bin/probe.rs` printing an unsupported message and exiting nonzero (`std::process::exit(1)`) when `cfg(uring)` is unset (matching `rs/moq-uring/src/bin/probe.rs:23-26` so `bench/run.sh:515-527` never misreads an unsupported arch as `io_uring`-capable), using empty `fn main() {}` stubs only for examples/benches that do not report host support, so `cargo check --workspace --all-targets` and `--features _probe` succeed on 32-bit Linux.
- **`rs/moq-tokio/Cargo.toml`, `rs/moq-tokio/src/lib.rs`, `rs/moq-relay/src/{main,relay}.rs`, `rs/moq-cli/src/main.rs`, `rs/moq-boy/src/main.rs`**:
  - Move `tikv-jemallocator` and `tikv-jemalloc-ctl` under `[target.'cfg(unix)'.dependencies]` and gate `pub mod jemalloc`, every binary's `#[global_allocator]` / profiler task hook, and every corresponding `#[cfg(not(feature = "jemalloc"))]` fallback on `all(feature = "jemalloc", unix)` / `not(all(feature = "jemalloc", unix))` so `--features jemalloc` compiles cleanly on Windows without changing Unix behavior.
- **`rs/moq-relay/src/shutdown.rs`**:
  - On `#[cfg(windows)]`, register `ctrl_c()`, `ctrl_break()`, `ctrl_close()`, and `ctrl_shutdown()` (falling back gracefully if a handler is unavailable in a non-console environment) and `tokio::select!` across all of them in `Signals::next()`. Note that Windows terminates processes ~5 seconds after `CTRL_CLOSE_EVENT`/`CTRL_SHUTDOWN_EVENT` (shorter than `moq-relay`'s 10s default drain at `rs/moq-relay/src/lib.rs:66`), so document that console-close/system-shutdown drains are bounded by Windows' ~5s exit window (or pass a shorter capped drain when triggered by `ctrl_close`/`ctrl_shutdown` so GOAWAY and auth `end` reporting flush before OS termination) while keeping full drain on `ctrl_c`/`ctrl_break`.
- **`rs/qmux/src/socket/native.rs`**:
  - Broaden `target_os = "linux"` to `any(target_os = "linux", target_os = "android")` and `target_os = "macos"` to `any(target_os = "macos", target_os = "ios")` across `SendBuffer`, `TcpStats`, `TCP_INFO` / `TCP_CONNECTION_INFO`, and `TCP_NOTSENT_LOWAT`.
- **Verification**:
  - Verify cross-target checks (`just rs check`, `just rs cross` / Android / iOS / Windows / FreeBSD / 32-bit Linux `cargo check --workspace --all-targets` where toolchains exist, plus `cargo check -p moq-tokio -p moq-relay -p moq-cli -p moq-boy --features jemalloc` on Windows) and unit tests in `moq-relay` and `qmux`.

Public API: none (`moq_tokio::jemalloc` never compiled on non-Unix targets). Wire: none.

## Hosts

- windows - verify `--features jemalloc` compiles across `moq-tokio`, `moq-relay`, `moq-cli`, and `moq-boy` and `moq_relay::shutdown::Signals` registers Windows console control handlers

## Related

- [Strip leaked tokio/runtime dependencies from poll-only Rust crates](/quest/0.22.x/strip-leaked-tokio-deps.md) - companion target and feature hygiene
