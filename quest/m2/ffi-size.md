# [M] Shrink moq-ffi's native libraries without costing throughput

## Goal

Every SDK's `moq-ffi` native library is smaller by at least the first two
reductions below, and the third if the maintainer approves dropping
`moq-transport` (Waiting), with `just kt bench` (`dev.moq.FfiBench`) and the codec
benches unchanged, and a size check that reports each target's deflated size
so growth shows up in review.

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

The reductions, with estimated savings per Kotlin release:

1. Ship stripped libraries. The symbol table stays only because UniFFI's
   bindgen reads it (`profile.release.package.moq-ffi`); generate bindings from
   an unstripped build and strip what ships. Measured on the Nightly package:
   86.6 MB of libraries to 81.5 MB, about 5.1 MB a release (6% per ELF or
   Mach-O library; the DLL has none). A stripped Mach-O dylib needs re-signing.
2. Drop dependencies the bindings never use: `EnvFilter`'s regex (0.34 MiB;
   `tracing_subscriber::filter::Targets` parses `RUST_LOG` without one), and
   `notify` and `toml` (0.16 MiB), behind `moq-tokio` features `moq-ffi`
   leaves off. About 0.5 MiB of code, 2%, or 2 MB a release. `reqwest` and
   `hyper` (0.39 MiB) stay: an `http://` relay URL fetches its
   `/certificate.sha256` with them, and the Kotlin smoke lane uses it.
3. Build `moq-ffi` without `moq-transport`, behind a `moq-net` feature: 1.18 MiB
   of code, 5%, or 4.5 MB a release. Throughput is unchanged, but the bindings
   could no longer reach a relay that speaks only `moq-transport`.

Rejected: `opt-level = "s"` or `"z"` (2.6x to 5.3x the CPU per MB at 1 MiB
frames through the FFI), `panic = "abort"`, xz-compressed JVM libraries (a
custom loader), and per-platform classifiers (Central counts every file).

The first two save about 7 MB, leaving a Kotlin release at about 84 MB; the
third, if approved, brings it to about 79 MB. Either way it stays over Maven
Central's 78 MB monthly default, so the `0.22.0` cut still needs the higher
limit [kt-ffi-maven-0428](/quest/m0/kt-ffi-maven-0428.md) asks Sonatype for;
these reductions buy headroom under it and a smaller download for every SDK,
and the cut does not wait on the `moq-transport` decision.

## Waiting

- Maintainer: may the bindings drop `moq-transport` support to save about 5% of each native library (1.18 MiB of 22 MiB of code, about 4.5 MB of a 91 MB Kotlin release)? Without it, a Kotlin, Swift, Python, Go, Dart, or C++ app could connect only to relays that speak `moq-lite`.
  - Keep it (Recommended) - the bindings stay able to reach any MoQ relay, and the other two reductions save about 7 MB without a feature trade
  - Drop it - saves about 4.5 MB a Kotlin release, at the cost of interop with relays that speak only `moq-transport`

## Related

- [Kotlin moq-ffi releases fit Maven Central's publishing limits](/quest/m0/kt-ffi-maven-0428.md) - the monthly limit these reductions help fit
