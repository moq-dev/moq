# [S] Drop nix from kio by calling libc::clock_gettime directly

## Goal

Remove `nix` from `rs/kio/Cargo.toml` so `kio` stops pulling `nix` (`cfg_aliases`, `bitflags`, `build.rs`) and `libc/extra_traits` (which forces Cargo to compile `libc` twice in downstream workspaces whose build dependencies use `libc` without `extra_traits`), without breaking `kio`'s public API or sleep-adjusted clock tracking on Linux, Android, and Apple hosts.

Non-goals: trimming `rand`'s default features (verified `rs/kio/src/clock/random.rs:13,26,34` calls `rand::rng()` and `rand::random()`, which require `rand`'s default `std`/`std_rng`/`sys_rng`/`thread_rng`); breaking `kio` `0.7.x` semver; or removing the `unsafe` Cargo feature before `0.23` (owned by [Make unsafe unconditional](/quest/0.23/drop-unsafe-feature.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation & dep trims): ✅ drop `nix` from `kio` now by calling `libc::clock_gettime` directly under `#[cfg(feature = "unsafe")]` (returning `Duration::ZERO` under `not(feature = "unsafe")` until `0.23` drops the `unsafe` feature) and keep `rand` default features intact because `rs/kio/src/clock/random.rs` calls `rand::rng()` / `rand::random()` (rejected: keeping optional `nix` under `not(unsafe)`; deferring `nix` removal to `0.23`; trimming `rand` features).

Verified state on `main`:
- `rs/kio/Cargo.toml:71-73`: Linux/Android/Apple target dependencies already declare optional `libc = { workspace = true, optional = true }` (enabled by `default = ["unsafe"]`) alongside `nix = { workspace = true, features = ["time"] }`.
- `rs/kio/src/clock/runtime.rs:64-90`: `suspended()` is the sole `nix` call site in `kio`, calling `ClockId::from_raw(id).now()` on `CLOCK_BOOTTIME`/`CLOCK_MONOTONIC` (Linux/Android) or `CLOCK_MONOTONIC_RAW`/`CLOCK_UPTIME_RAW` (Apple).
- `rs/kio/src/lib.rs`: enforces `#![cfg_attr(not(feature = "unsafe"), forbid(unsafe_code))]`, and `rs/kio/Cargo.toml:123` warns on `undocumented_unsafe_blocks`.

Steps:

1. In `rs/kio/Cargo.toml`, remove `nix = { workspace = true, features = ["time"] }`. Audit root `Cargo.toml` and workspace crates; if `kio` was the last consumer of `nix`, remove `nix` from root `[workspace.dependencies]` too.
2. In `rs/kio/src/clock/runtime.rs:64-96`:
   - Gate the `suspended()` host-clock implementation on `#[cfg(all(feature = "unsafe", any(target_os = "linux", target_os = "android", target_vendor = "apple")))]`.
   - Replace `nix::time::ClockId::from_raw(id).now()` with a small helper calling `libc::clock_gettime(id, ts.as_mut_ptr())` into `std::mem::MaybeUninit::<libc::timespec>::uninit()` with an explicit `// SAFETY:` comment, checking the return status (`== 0`), validating non-negative `tv_sec`/`tv_nsec`, and converting to `std::time::Duration` while preserving the existing 3-sample bracketing logic.
   - Route the complementary `#[cfg(not(all(feature = "unsafe", any(target_os = "linux", target_os = "android", target_vendor = "apple"))))]` fallback to `std::time::Duration::ZERO` (with a comment noting `0.23` drops the `unsafe` feature).
3. Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml` (`cargo hakari generate`), and `rs/Cargo.nix` (`just rs cargo-nix`), reporting before/after crate counts in the PR body.
4. Verify both default and `--no-default-features` builds (`cargo check -p kio --no-default-features`, `cargo test -p kio`, `cargo tree -p kio -e normal` confirming `nix` is absent and `libc` no longer enables `extra_traits`), `just api-diff --deny --changed=origin/main`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14037](https://github.com/moq-dev/moq/issues/14037)

## Related

- [Make unsafe unconditional in kio, kixel-net, and moq-net](/quest/0.23/drop-unsafe-feature.md) - removes the `not(feature = "unsafe")` fallback in `kio 0.8`
