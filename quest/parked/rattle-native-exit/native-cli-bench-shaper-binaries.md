# [M] Compile moq-cli, moq-bench, and moq-shaper as cross-platform native Rattle binaries

## Goal

Assemble and ship the `moq` CLI (`rs/moq-cli`), `moq-bench` (`rs/moq-bench`), and `moq-shaper` (`rs/moq-shaper`) as standalone native Rattle executables compiled via `mir2llvm` hosted builds across all shipping targets - Linux (`x86_64`, `aarch64`, and `armv7-unknown-linux-gnueabihf` for 32-bit ARM V4L2 boards per `.github/workflows/moq-cli.yml:26` and `doc/setup/install.md`), macOS (`aarch64`), and Windows (`x86_64`, `aarch64`) - wiring `rattle/moq_cli_core`, `rattle/moq_bench`, `rattle/moq_shaper`, all `0.24` Rattle gateway/media/mux/net cores, `[external]` `moq-dev/kuic` native Rattle transport (`kuic`, `kuic-sock`, `qmux`, `kuic-crypto`/`rind-c`), native Rattle CLI arg parsing (`kixel-ai/snek#957`), and native Rattle cross-platform sockets/event loops (`kixel-ai/rattle#11`, `#236`, `#252`, `kixel-ai/snek#955`, `#961`) - and delete the Rust `clap`/Tokio `rs/moq-cli`, `rs/moq-bench`, and `rs/moq-shaper` binaries only once every shipping target runs natively (never dropping `armv7` without an explicit maintainer breaking decision).

Non-goals: breaking existing `moq` CLI subcommands, flags, env vars, exit codes, or machine-readable JSON output; removing `crates.io` `moq-cli` installation if Rust users still expect a published `mir2rs` package (verify packaging choice alongside [crates-io-linked-mir2rs-publish.md](/quest/parked/rattle-native-exit/crates-io-linked-mir2rs-publish.md)).

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ replace the Rust `moq-cli`, `moq-bench`, and `moq-shaper` executables with cross-platform native Rattle binaries once Windows/macOS hosted syscalls (`kixel-ai/rattle#236`, `#252`, `kixel-ai/snek#955`, `#961`) and CLI arg parsing (`kixel-ai/snek#957`) land, retiring `clap`, `tokio`, and the last Rust gateway socket loops (`moq-rtmp`, `moq-rtsp`, `moq-srt`) from our shipped binaries (rejected: shipping Rust CLI/tool binaries indefinitely alongside native Rattle cores).

### Steps

1. **Native Rattle `moq-shaper` and `moq-bench` executables:**
   - Wire `rattle/moq_shaper` and `rattle/moq_bench` directly onto native Rattle UDP/QUIC sockets and CLI arg parsing (`kixel-ai/snek#957`), verifying deterministic seeded bufferbloat shaping and benchmark load generation against existing test suites, and delete Rust `rs/moq-shaper` and `rs/moq-bench`.
2. **Native Rattle `moq` CLI binary:**
   - Assemble `rattle/moq_cli_bin` over all canonical Rattle crates (`moq_host`, `moq_reconnect`, `moq_auth`, `moq_mux_*`, `moq_hls_*`, `moq_archive`, `moq_webrtc`, `moq_rtmp`, `moq_rtsp`, `moq_srt`, `moq_watch`, `moq_publish`, `moq_transcode`, `moq_audio_*`, `moq_video_*`, `moq_stats`, `moq_cli_core`) and `[external]` `moq-dev/kuic` + `moq-dev/kodecs`, replacing `clap`, `tokio`, and the remaining Tokio TCP/UDP socket loops in `moq-{rtmp,rtsp,srt}` with native Rattle event loops (`epoll`/`io_uring` on Linux, `kqueue` on macOS, Winsock2/IOCP on Windows).
   - Wire release binary packaging (`moq.sh`, Nix flake via `kixel-ai/snek#956`, GitHub Release tarballs/zips across Linux/macOS/Windows) and delete the Rust `rs/moq-cli` binary shell.
3. **Verify:** Run `snek prove --check`, `just test interop --changed origin/main`, `moq-cli` integration & docs tests (`docs_test.rs`, `listen_test.rs`), cross-platform CI (`platform.yml` Linux/macOS/Windows), and `just ci`.

Public API: none (CLI interface, flags, and JSON output preserved). Wire: none.

## Role

- advice - cross-platform native Rattle executable assembly and CLI verification

## Waiting

- kixel-ai/rattle: land 32-bit stdlib proofs (`#11`, for `armv7-unknown-linux-gnueabihf`), cross-platform host/signals (`#236`), and macOS `kqueue`/BSD UDP + Windows Winsock2/IOCP/UDP offload stdlib primitives (`#252`). Check that `#11`, `#236`, and `#252` are closed and pinned in `snek.toml`.
- kixel-ai/snek: land 32-bit `armv7` hosted adoption (`quest/m21/adopt-32bit-stdlib-proofs.md`), hosted Linux/macOS networking syscalls (`#955`), Windows hosted runtime + UDP offload shims (`#961`), CLI arg parsing (`#957`), and Nix packaging (`#956`). Check that `#955`, `#956`, `#957`, `#961`, and `adopt-32bit-stdlib-proofs.md` are completed and published in the pinned `snek` release.
- moq-dev/web-transport: land native Rattle `kuic`, `kuic-sock`, `kio`, and `kuic-crypto` (`moq-dev/web-transport#755`–`#757`). Check that `#755`–`#757` are closed.

## Required

- [Rewrite moq-shaper, moq-bench, and moq-cli pure cores in native Rattle](/quest/0.24/rattle-relay-and-client-cores/cli-parsers-and-shaper-core.md) - `0.24` pure Rattle cores for these binaries
- [Rewrite moq-rtmp, moq-rtsp, and moq-srt bridge state machines in native Rattle](/quest/0.24/rattle-gateways/rtmp-rtsp-srt-bridges.md) - gateway Rattle bridges linked directly into the native `moq` CLI
- [Extract kuic stack into moq-dev/kuic (renamed from moq-dev/web-transport)](/quest/0.24/extract-kuic-repo/README.md) - establishes the upstream `moq-dev/kuic` transport repository

## Hosts

- linux - primary build, proving, and interop verification (`x86_64` and `aarch64`)
- macos - ARM64 macOS hosted executable verification
- windows - Windows hosted executable verification
