# [XS] Rewrite archive, HLS, WebRTC, RTMP, RTSP, and SRT gateway cores in native Rattle

## Goal

Move all protocol, layout, playlist, signaling, rate-control, and MoQ-bridge state machines across `rs/moq-archive`, `rs/moq-hls`, `rs/moq-webrtc`, `rs/moq-rtmp`, `rs/moq-rtsp`, and `rs/moq-srt` into proven `#![never_panics]` `#![total]` native Rattle crates (`rattle/`), graduating `kixel-ai/snek`'s proven `moq_archive` and `moq_webrtc` shadow ports and adopting `moq-dev/kodecs`'s native-Rattle `kodecs-{webrtc,rtmp,rtsp,srt}` crates so third-party Rust protocol crates (`str0m`, `rind-str0m`) are deleted (keeping `m3u8-rs` as the dev/fuzz differential test oracle in `rs/moq-hls`) and every gateway publishes to `crates.io` via `snek`/`mir2rs`.

Once all six child quests merge, verify combined proofs (`snek prove --check`, `snek upload --check`, `snek rs verify-package`), file/confirm retirement of `kixel-ai/snek`'s superseded `moq_archive*` and `moq_webrtc`/`webrtc_*` shadow ports, and delete this epic `README.md`.

Non-goals: replacing HTTP/object-store/socket I/O loops (`axum`, `reqwest`, `object_store`, `tokio` sockets) in this epic - those move to native Rattle HTTP/S3/sockets in [native-auth-hls-archive-io.md](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md) and [native-cli-bench-shaper-binaries.md](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md); changing public gateway HTTP/SDP/HLS/archive wire contracts.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ migrate all six gateway/archive crates onto native Rattle across six parallel `[M]` quests in `0.24`, overturning the retired `parked/webrtc-kodecs-shared-rtp-nack.md` wait on Rust `algesten/str0m` now that `moq-dev/kodecs` implements clean-room native-Rattle `kodecs-webrtc` in-tree with shared RTP payload NACK history (awaiting crates.io publication) (rejected: leaving gateways in Rust; waiting indefinitely on `algesten/str0m`).

Parallel child quests:

1. [archive-core.md](/quest/0.24/rattle-gateways/archive-core.md) (`[M]`): graduate `kixel-ai/snek/rattle/{moq_archive,moq_archive_objects}` into `rattle/` and cut `rs/moq-archive` over via `mir2rs`.
2. [hls-playlist-and-export.md](/quest/0.24/rattle-gateways/hls-playlist-and-export.md) (`[M]`): rewrite `rs/moq-hls` M3U8 playlist engine, LL-HLS state machine, and export engine in native Rattle (retaining `m3u8-rs` as the dev/fuzz differential oracle).
3. [hls-import-and-server.md](/quest/0.24/rattle-gateways/hls-import-and-server.md) (`[M]`): rewrite `rs/moq-hls` ingest scheduler and HTTP route/header decision logic in native Rattle.
4. [webrtc-graduate-rattle.md](/quest/0.24/rattle-gateways/webrtc-graduate-rattle.md) (`[M]`): graduate `kixel-ai/snek/rattle/{moq_webrtc,webrtc_mux,webrtc_ice,webrtc_rate,webrtc_sdp}` into `rs/moq-webrtc` (unblocked immediately).
5. [webrtc-adopt-kodecs.md](/quest/0.24/rattle-gateways/webrtc-adopt-kodecs.md) (`[M]`): replace `str0m` + `rind-str0m` with published native-Rattle `kodecs-webrtc` (delivering shared RTP payload NACK history and retiring `#13701` workarounds).
6. [rtmp-rtsp-srt-bridges.md](/quest/0.24/rattle-gateways/rtmp-rtsp-srt-bridges.md) (`[M]`): rewrite `rs/moq-rtmp`, `rs/moq-rtsp`, and `rs/moq-srt` MoQ bridge state machines in native Rattle over `kodecs-{rtmp,rtsp,srt}`.

Public API: none (internal cutovers preserving public Rust and HTTP/SDP/HLS/archive contracts). Wire: none.

## Related

- [Replace axum, reqwest, object_store, and serde_json in moq-auth, moq-hls, moq-archive, and moq-webrtc with native Rattle I/O](/quest/parked/rattle-native-exit/native-auth-hls-archive-io.md) - final HTTP/S3/JSON Rust exit once `kixel-ai/snek#952`/`#953`/`#957` land

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
