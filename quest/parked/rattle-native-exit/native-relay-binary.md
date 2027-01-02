# [M] Assemble and cut over native Rattle moq-relay server binary

## Goal

Assemble the production native Rattle `moq-relay` server executable directly in `moq-dev/moq` across all shipping release targets (Linux `x86_64` and `aarch64` via `io_uring` + `Landlock` + `SCM_RIGHTS`, macOS `aarch64-apple-darwin` via `kqueue` for Homebrew/tarball and local demos, and Windows `x86_64-pc-windows-msvc` via Winsock2/IOCP for winget/zip and local demos; `.github/workflows/release-binary.yml`) over our canonical native Rattle crates (`rattle/{moq_host,moq_auth,moq_relay,moq_handoff,moq_rotate,moq_drain,moq_stats}`, `[external]` native Rattle `kuic`/`kongest`/`kuic-sock`/`kuic-uring`/`qmux` from `moq-dev/kuic`, `kixel-ai/snek#952` `rind-c` TLS, and `kixel-ai/snek#953` native Rattle HTTP/1.1 + WebSocket for `/announced`, `/fetch`, `/health`, `/metrics`, `/ws`), with `sd-notify` and `specs/Allows.antt` / `proofs/Guarantee.antt` bounds - superseding closed [#15166](https://github.com/moq-dev/moq/issues/15166), matching or beating Rust `moq-relay` on `just bench-relay` and `just bench-profile instructions`, and retiring the Rust `rs/moq-relay` binary and `rs/moq-uring` only once every shipping target runs natively.

Non-goals: keeping a second permanent Rust production relay binary beside the native Rattle relay once benchmarks, soak, and mixed-cluster rollout pass; reintroducing shadow ports in `kixel-ai/snek`; claiming Rattle MIR proofs cover `mir2llvm`, `hosted.c`, or `rind-c` foreign code.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ replace closed experimental `#15166` with this concrete production cutover quest in `parked/rattle-native-exit/` gated explicitly on upstream `io_uring`, hosted `[foreign]`, `rind-c`, HTTP, UDP offload, and `moq-dev/kuic`'s Rattle `kuic`/`kuic-uring` (rejected: leaving `moq-relay` as a permanent Rust Tokio/`io-uring` server binary).

### Steps

1. **Wire canonical native Rattle crates (zero shadow ports):**
   - Assemble `rattle/moq_relay_bin` importing `moq-dev/moq`'s canonical `rattle/{moq_host,moq_auth,moq_relay,moq_handoff,moq_rotate,moq_drain,moq_stats}` and `[external]` `moq-dev/kuic` native Rattle `kuic`, `kongest`, `kuic_demux`/`kuic_sock`, `kuic_uring`, `kuic_crypto`, and `qmux`.
   - Link `kixel-ai/rind` (`rind-c`, `kixel-ai/snek#952`) as the sole audited `[foreign]` staticlib for TLS 1.3 / mTLS / QUIC packet protection / JWT verification, and serve `/announced`, `/fetch`, `/health`, `/metrics`, and `/ws` via shared native Rattle HTTP/WS (`kixel-ai/snek#953`).
2. **Thread-per-core Linux `io_uring`, confinement, handoff, and cross-platform event loops:**
   - On Linux (`x86_64`, `aarch64`): run one thread-per-core worker loop over native Rattle `io_uring` (`kixel-ai/rattle#10`, `kixel-ai/snek#597`), UDP GSO/GRO/ECN/PKTINFO + `SO_ATTACH_REUSEPORT_CBPF` (`kixel-ai/snek#961`), `SCM_RIGHTS` socket handoff (`kixel-ai/rattle` `m2/linux-seccomp-and-scm-rights.md`), `Landlock` worker confinement, and `specs/Allows.antt` OOM-abort guards on steady-state worker allocations.
   - On macOS (`aarch64-apple-darwin`) and Windows (`x86_64-pc-windows-msvc`): run the native Rattle `kqueue` / Winsock2-IOCP socket loop (`kixel-ai/rattle#236`, `#252`, `kixel-ai/snek#955`, `#961`) so Homebrew (`release-brew.yml`), winget (`release-winget.yml`), GitHub tarballs/zips, and local contributor demos all ship native Rattle `moq-relay` with zero platform drop.
   - Package for NixOS/container fleet deployment via `kixel-ai/snek#956`.
3. **Benchmark, interop, and Rust relay retirement:**
   - Verify full wire interop (`moq-lite-01..08`, `kixel-00`, `moq-transport`, WebTransport, WebSocket/QMux, cluster handoff, hostile-peer bounds), run `just bench-relay` and `just bench-profile instructions` (`chat`, `fanout`, `video`) confirming instructions/frame and RSS meet or beat the Rust relay baseline, document the proven-vs-SMT-validated-vs-tested trust boundary, and retire the Rust `rs/moq-relay` executable and `rs/moq-uring` (keeping `crates.io` library embedders served via `mir2rs` if needed).

Public API: none (CLI flags, TOML config, HTTP routes, and wire protocols preserved). Wire: none.

## Role

- advice - native Rattle `io_uring` server assembly, confinement proofs, and relay benchmarking

## Waiting

- kixel-ai/rattle: land Linux `io_uring` (`#10` / `m2/linux-io-uring.md`), `SCM_RIGHTS` (`m2/linux-seccomp-and-scm-rights.md`), cross-platform host/signals (`#236`), and macOS `kqueue`/BSD UDP + Windows Winsock2/IOCP/UDP offload stdlib primitives (`#252`). Check that `#10`, `#236`, and `#252` are closed and pinned in `snek.toml`.
- kixel-ai/snek: land hosted Linux `io_uring` (`#597`), hosted `[foreign]` linking (`#869`), `rind-c` TLS wrapper (`#952`), native Rattle HTTP/WS (`#953`), Linux/macOS hosted syscalls (`#955`), and Windows hosted runtime + UDP offload/cBPF shims (`#961`). Check that `#597`, `#869`, `#952`, `#953`, `#955`, and `#961` are closed and included in the pinned `snek` release.
- moq-dev/web-transport: land native Rattle `kongest`, `kuic`, `kuic-sock`, `kuic-uring`, and `kuic-crypto` (`moq-dev/web-transport#755`–`#757`) in `moq-dev/kuic`. Check that `#755`, `#756`, and `#757` are closed.

## Required

- [Graduate moq_relay handoff, cluster rotation, admission, and drain cores into native Rattle](/quest/0.24/rattle-relay-and-client-cores/relay-handoff-and-cluster.md) - prerequisite `0.24` Rattle relay cores
- [Extract kuic stack into moq-dev/kuic (renamed from moq-dev/web-transport)](/quest/0.24/extract-kuic-repo/README.md) - establishes the upstream `moq-dev/kuic` transport repository

## Related

- [moq-dev/moq#15166](https://github.com/moq-dev/moq/issues/15166) - prior closed experimental native relay issue superseded by this production plan

## Hosts

- linux - `io_uring`, `Landlock`, `SCM_RIGHTS`, proving, and relay benchmarks require Linux (`x86_64` and `aarch64`)
- macos - ARM64 macOS Homebrew/tarball and local demo verification
- windows - Windows winget/zip and local demo verification
