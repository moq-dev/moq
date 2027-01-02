# [S] Complete full exit from Rust across moq-dev/moq binaries, FFI, and crates.io publishing

## Goal

Finish the full exit from Rust across `moq-dev/moq` once all `0.24` native Rattle core epics (`rattle-kixel-push`, `moq-auth-rattle`, `rattle-hang-catalog`, `rattle-mux`, `rattle-gateways`, `rattle-media`, `rattle-relay-and-client-cores`), the `moq-dev/kuic` native Rattle transport rewrite ([moq-dev/web-transport#755](https://github.com/moq-dev/web-transport/issues/755)–[#757](https://github.com/moq-dev/web-transport/issues/757)), and the tracked upstream `kixel-ai/rattle` + `kixel-ai/snek` capabilities land:

- Every shipped binary (`moq-relay`, `moq` CLI, `moq-bench`, `moq-shaper`) compiles as a native Rattle executable (`x86-model` or `mir2llvm` hosted with thin `[foreign]` shims for `kixel-ai/rind` crypto and OS/GPU/audio drivers - zero `rustc`/Tokio on the hot path).
- Every native SDK binding (`moq-ffi` across Python, C++, C, Go, Swift, Kotlin) and `moq-gst` (GStreamer plugin) builds via `snek ffi` / `mir2llvm` with pure-Rattle async event-loop drivers and zero Rust `tokio` `staticlib` or `gstreamer-rs`.
- Every published `crates.io` crate builds via `snek`/`mir2rs` with cross-crate dependency linking (`kixel-ai/snek#960`) and pure-Rattle `snek release` publishing (`kixel-ai/snek#945`), retiring the Rust monorepo harness crates (`rs/xtask`, `rs/test-env`, `rs/moq-net-tests`, `rs/moq-interop`, `rs/moq-android-test`, `rs/moq-uring`, `rs/workspace-hack`, `rs/workspace-features`).

Once all child quests merge, audit the repository to confirm zero hand-written Rust protocol/application/binary code remains outside `kixel-ai/rind` and minimal optional `crates.io` adapters (such as `moq-tokio`), update `doc/setup/repository.md` and `VISION.md` (with maintainer agreement), and delete this epic `README.md`.

Non-goals: rewriting `kixel-ai/rind` out of Rust (explicitly exempted for Lean-verified crypto/TLS); dropping `crates.io` Rust package publishing (`snek`/`mir2rs` continues serving Rust consumers).

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ place the upstream-gated native executable, OS/HTTP/GPU foreign-shim, pure-Rattle `snek ffi`/GStreamer, and linked-`mir2rs` `crates.io` exit quests in `parked/rattle-native-exit/` with explicit upstream `## Waiting` conditions (while all pure sans-IO Rattle core migrations proceed unblocked in `0.24/`) so every single one of `moq-dev/moq`'s 41 `rs/` crates has a complete end-to-end exit plan without blocking `0.24` (rejected: keeping permanent Rust Tokio/Axum/object_store/cpal/gstreamer-rs shells; leaving native binary/FFI exit unplanned).

Parallel child quests (each independently unblocked as its specific upstream `kixel-ai/rattle`, `kixel-ai/snek`, and `moq-dev/kuic` prerequisites land):

1. [native-relay-binary.md](/quest/parked/rattle-native-exit/native-relay-binary.md) (`[M]`): standalone native Rattle `moq-relay` executable (`io_uring`, `SCM_RIGHTS`, `Landlock`, `rind-c` TLS, native Rattle `kuic`), retiring Rust `rs/moq-relay` binary and `rs/moq-uring`.
2. [native-auth-hls-archive-io.md](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md) (`[M]`): replace `axum`, `reqwest`, `object_store`, `serde_json`, `jsonwebtoken`, and `tokio` in `moq-auth`, `moq-hls`, `moq-archive`, and `moq-webrtc` with native Rattle HTTP/S3/JSON/`rind-c`.
3. [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md) (`[M]`): replace Rust `cpal`/`ash`/`cudarc`/`objc2`/`windows`/`ashpd`/`libloading` shells in `moq-audio` and `moq-video` with thin native Rattle `[foreign]` C/ObjC/COM shims and runtime `dlopen`/`dlsym`.
4. [native-cli-bench-shaper-binaries.md](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md) (`[M]`): compile `moq` (`moq-cli`), `moq-bench`, and `moq-shaper` as cross-platform native Rattle executables across Linux, macOS, and Windows.
5. [ffi-pure-rattle-and-gst-plugin.md](/quest/parked/rattle-native-exit/ffi-pure-rattle-and-gst-plugin.md) (`[M]`): Stage 3 of `snek-ffi-v2.md` (retire Rust `tokio` `staticlib` drivers in `moq-ffi` + migrate `moq-android-test`) and rewrite `rs/moq-gst` as a direct `mir2llvm` C-ABI GStreamer plugin.
6. [crates-io-linked-mir2rs-publish.md](/quest/parked/rattle-native-exit/crates-io-linked-mir2rs-publish.md) (`[S]`): adopt pure-Rattle `snek release` + cross-crate `mir2rs` linking for `crates.io` publishing and retire the Rust monorepo harness crates (`xtask`, `test-env`, `moq-net-tests`, `moq-interop`, `workspace-hack`, `workspace-features`).
7. [downstream-rattle-client-runtime.md](/quest/parked/rattle-native-exit/downstream-rattle-client-runtime.md) (`[M]`): expose a curated native Rattle `[external]` MoQ client runtime facade (`rattle/moq_client`) shared by `moq` CLI and downstream zero-Rust Rattle binaries.
8. [downstream-rattle-media-producers.md](/quest/parked/rattle-native-exit/downstream-rattle-media-producers.md) (`[M]`): expose curated native Rattle `[external]` media producer interfaces on `rattle/moq_video_{encode,io}` (Vulkan opaque-FD NVENC/RADV + encoder-agnostic software H.264) and `rattle/moq_audio_{bus,dsp}` (Opus).
9. [relay-af-xdp-spike.md](/quest/parked/rattle-native-exit/relay-af-xdp-spike.md) (`[M]`): measure an opt-in Linux `AF_XDP` zero-copy UDP socket backend beneath native Rattle `moq-relay` and `moq-dev/kuic` once `relay-fast-path` crosses `<10k instr/frame`.

Public API: breaking internal binary/workspace retirements only where noted per child quest; published `crates.io` Rust crates continue shipping via `snek`/`mir2rs`. Wire: none.

## Related

- [moq-dev/web-transport#755](https://github.com/moq-dev/web-transport/issues/755) - native Rattle `kongest`, `kuic`, and HTTP/3 WebTransport in `moq-dev/kuic`
- [moq-dev/web-transport#756](https://github.com/moq-dev/web-transport/issues/756) - native Rattle `kuic-sock`, `kio`, `kuic-uring`, and `web-transport` FFI/Node in `moq-dev/kuic`
- [moq-dev/web-transport#757](https://github.com/moq-dev/web-transport/issues/757) - `kuic-crypto` native Rattle policy core + `kixel-ai/rind` foreign TLS/crypto boundary

## Hosts

- linux - final proof audit, native binary verification, and `snek release` checks run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
