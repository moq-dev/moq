# [S] Delete sysinfo from moq-relay with direct OS and cgroup v1 reads

## Goal

`moq-relay` drops `sysinfo 0.40.5` and reads host total/available physical memory
and cgroup v1 memory limits directly beside its existing cgroup v2 parser
(`rs/moq-relay/src/cache/cgroup.rs`), removing 8 crates from `moq-relay`, including
`ntapi`, `objc2-io-kit`, and the sole `windows 0.62.2` (+ 4 `windows-*`, 22
Win32/Wdk features) edge in `moq-relay`, while preserving cache headroom and
percentage-size resolution (`rs/moq-relay/src/size.rs:30`) on Linux, macOS, and
Windows.

Non-goals: changing the cache headroom governor, percentage cache sizing semantics,
PSI trigger logic, or cgroup v2 parsing.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit): ✅ delete `sysinfo`
from `rs/moq-relay/Cargo.toml:81` and replace `total_memory()` (`cache.rs:224-230`),
`available()` (`cache.rs:262-268`), and the cgroup v1 fallback (`cache.rs:241-258`)
with ~60 lines of direct platform and cgroup v1 reads (rejected: keeping `sysinfo`
+ `windows 0.62` / `ntapi` / `objc2-io-kit` for memory queries).

Implementation:

1. In `rs/moq-relay/src/cache/cgroup.rs`, complete the cgroup v1 path that
   `Lookup::V1Candidate` currently delegates to `sysinfo`: read the v1 `memory`
   controller path from `/proc/self/cgroup` and compute `total` and `available` from
   `memory.limit_in_bytes`, `memory.usage_in_bytes`, and `memory.stat`
   (`total_inactive_file` / `cache`), mirroring how `cgroup::lookup` already handles
   cgroup v2.
2. Replace `sys.total_memory()` (`rs/moq-relay/src/cache.rs:224-230`, called by
   `rs/moq-relay/src/size.rs:30`) and `sys.available_memory()`
   (`rs/moq-relay/src/cache.rs:262-268`) with one small platform helper returning
   both `(total, available)` physical memory:
   - Linux: parse `MemTotal:` and `MemAvailable:` (falling back to `MemFree:`) in
     `/proc/meminfo`.
   - macOS: `sysctl` `hw.memsize` for total and
     `host_statistics64(mach_host_self(), HOST_VM_INFO64, ...)` (via `libc`,
     already on Unix) for available.
   - Windows: `GlobalMemoryStatusEx` via a minimal `extern "system"` declaration or
     `windows-sys` (`Win32_System_SystemInformation`), returning `ullTotalPhys`
     and `ullAvailPhys`.
3. Remove `sysinfo` from `rs/moq-relay/Cargo.toml:81`, regenerate `Cargo.lock`,
   `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`, and confirm `sysinfo`,
   `ntapi`, `objc2-io-kit`, and `windows 0.62` no longer appear in
   `cargo tree -p moq-relay -e normal` (including `--target x86_64-pc-windows-msvc`).
4. Add unit tests for `/proc/meminfo` (both `MemTotal` and `MemAvailable`) and
   cgroup v1 parsing (mirroring the existing cgroup v2 tests) plus verifying
   `size.rs` percentage resolution still uses installed/cgroup total memory, run
   `cargo nextest run -p moq-relay`, and run `just ci` (including cross-lint for
   macOS/Windows).

Public API: none. Wire: none.
