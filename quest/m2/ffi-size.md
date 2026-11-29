# [M] Shrink moq-ffi's native libraries without costing throughput

## Goal

Every SDK's `moq-ffi` native library is smaller by the first two reductions
below, with `just kt bench` (`dev.moq.FfiBench`) and the codec benches
unchanged, and a size check that reports each target's deflated size so growth
shows up in review. The bindings keep `moq-transport`.

## Plan

`main`'s Kotlin package is 91.4 MB (Nightly run 46184281161's
`kotlin-package`), against Maven Central's default 78 MB a month. Measured on
`main`'s `linux-x86-64` release library (`llvm-nm -S`, 22.15 MiB of function
bytes):

- `moq-net` is 5.5 MiB: `moq-lite` 1.73 MiB, `moq-transport` (`moq_net::ietf`)
  1.18 MiB, `model::track` 1.17 MiB, `route` 0.41 MiB, `model::origin_impl`
  0.37 MiB. The largest functions are protocol state machines, led by
  `lite::publisher::Control::poll_serve` (144 KiB).
- The 4.3 MiB attributed to `std`, `core`, and `alloc` is generic code our
  crates instantiate, not the standard library's own: drop glue 1.53 MiB
  (6,316 functions), `alloc::collections` 1.08 MiB (B-tree and hash map per
  key type), `core::slice` and `core::iter` 0.86 MiB. Formatting is 0.16 MiB,
  backtrace symbolization 0.12 MiB, and panicking 0.02 MiB.
- UniFFI scaffolding is 0.94 MiB: 0.66 MiB of exported `uniffi_moq_ffi_fn_*`
  and `ffi_moq_ffi_*` functions and 0.28 MiB of `uniffi_core`.
- `Debug` and `Display` impls are 0.66 MiB (1,492 impls), serde 0.66 MiB.
- Unwinding, on since [#5447](https://github.com/moq-dev/moq/pull/5447), costs
  about 13% of each deflated library: `panic = "abort"` measured 11.70 MB
  against 13.47 MB. It stays, since `moq-ffi` and `moq-tokio` catch panics.
- Per target, x86-64 code is the largest; aarch64 is about 10% smaller;
  armv7's Thumb-2 is smallest raw but compresses worst. The Windows DLL grew
  39% from 0.4.27 to `main` (unwind tables) and carries no symbol table. Linux
  alone carries VA-API and NVENC (0.45 MiB), Android alone `libc++_shared`.

The reductions:

1. Ship stripped libraries. `rs/moq-ffi/build.rs` drops the cdylib's local
   symbols at link time in builds without debug info, which keeps the exported
   `UNIFFI_META_*` symbols UniFFI's bindgen reads, so every generator (maturin,
   CMake's prebuilt input, `build.sh --bindings-only`) still works on the
   shipped library and the linker signs the Mach-O dylib it writes. 5.5% to 8%
   of each deflated ELF or Mach-O library; the DLL has no symbol table.
2. Drop dependencies the bindings never use: `EnvFilter`'s regex,
   `notify`, and `toml`, behind `moq-tokio`'s `env-filter`, `watch`, and
   `toml` features, which `moq-ffi` leaves off. Without them `RUST_LOG` takes
   only `target=level` and field-presence directives and TLS files are read once. 3.2% of each
   deflated library. `reqwest` and `hyper` (0.39 MiB) stay: an `http://` relay
   URL fetches its `/certificate.sha256` with them, and the Kotlin smoke lane
   uses it.

Decided 2026-11-28 (maintainer): ✅ keep `moq-transport` in the bindings
(rejected: build `moq-ffi` without it, behind a `moq-net` feature, for 1.18 MiB
of code, about 4.5 MB a Kotlin release, at the cost of reaching relays that
speak only `moq-transport`).

Rejected: `opt-level = "s"` or `"z"` (2.6x to 5.3x the CPU per MB at 1 MiB
frames through the FFI), `panic = "abort"`, xz-compressed JVM libraries (a
custom loader), and per-platform classifiers (Central counts every file).

Together they save about 7.6 MB of a Kotlin release's 86.6 MB of libraries,
leaving it at about 84 MB, still over Maven Central's 78 MB monthly default, so
the `0.22.0` cut still needs the higher limit
[kt-ffi-maven-0428](/quest/m0/kt-ffi-maven-0428.md) asks Sonatype for.

## Waiting

- Maintainer: on macOS arm64, `just kt bench` moves 64 KiB and 1 MiB frames about 12% slower (814 to 696 MB/s, 926 to 811 MB/s, CPU per MB up 20%) once `moq-ffi` leaves `moq-tokio`'s `env-filter`, `watch`, and `toml` features off; every other case, and every case on x86_64 Linux, is within noise. Both builds run byte-identical machine code in the hot function, UniFFI's per-byte `Vec<u8>` copy loop; dropping unused code moved that 36-byte loop from inside one 64-byte cache line to across two. Any unrelated change can move it again, either way. Accept the result?
  - Accept it (Recommended) - it is code placement, not added work, and it flips with any change; the per-byte loop goes away with [rust2's exporter](/quest/m3/ffi-exporter.md), which owns the fix
  - Drop reduction 2 - restores today's placement until the next unrelated change, and gives up about 0.4 MB per library, 2.8 MB a Kotlin release
  - Align every loop to 64 bytes in release FFI builds (`-C llvm-args=-align-loops=64`) - pins placement, but pads every loop, costing size this quest is trying to save, by an unmeasured amount

## Related

- [Kotlin moq-ffi releases fit Maven Central's publishing limits](/quest/m0/kt-ffi-maven-0428.md) - the monthly limit these reductions help fit
