# [M] Replace axum, reqwest, object_store, and serde_json in moq-auth, moq-hls, moq-archive, and moq-webrtc with native Rattle I/O

## Goal

Retire the remaining Rust HTTP, object-store, JSON, and JWT shells (`axum`, `hyper`, `reqwest`, `object_store`, `rind-object-store`, `serde_json`, `jsonwebtoken`, `rind-jsonwebtoken`, `tokio`) across `moq-auth` (`serve`, `request`, `client`, `key`/`crypto`), `moq-hls` (`server`, `import`), `moq-archive` (`store`), and `moq-webrtc` (WHIP/WHEP HTTP + UDP) by wiring their `0.24` native Rattle cores directly onto shared native Rattle HTTP/1.1+HTTP/2 & S3 SigV4 (`kixel-ai/snek#953`), JSON/TOML (`kixel-ai/snek#957`), and `kixel-ai/rind` (`rind-c` TLS/X.509/JWT, `kixel-ai/snek#952`), while continuing to publish `crates.io` crates via `snek`/`mir2rs`.

Non-goals: rewriting `kixel-ai/rind` crypto out of Rust (`rind-c` is the explicit `[foreign]` crypto boundary); breaking HTTP APIs, JWKS/JWT token formats, S3/GCS/Azure/FS archive layouts, or WHIP/WHEP endpoints.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ replace `axum`, `reqwest`, `object_store`, `serde_json`, and `jsonwebtoken` in `moq-auth`, `moq-hls`, `moq-archive`, and `moq-webrtc` once `kixel-ai/snek#952`, `#953`, and `#957` ship shared native Rattle `rind-c`, HTTP/S3, and JSON libraries, deleting the remaining Rust shells from all four crates (rejected: permanently keeping Rust HTTP/S3/JSON wrappers around Rattle cores).

### Steps

1. **`moq-auth` full native Rattle cutover:** Replace `reqwest`/`axum`/`serde_json`/`rind-jsonwebtoken` in `rs/moq-auth` with native Rattle JWT/JWKS/HTTP/JSON over `kixel-ai/snek#952` (`rind-c`), `#953`, and `#957`, preserving all auth CLI/server/grant/lease tests and `crates.io` publication via `mir2rs`.
2. **`moq-archive` native Rattle S3/FS object store:** Replace `object_store` / `rind-object-store` with native Rattle local-FS + S3 SigV4 HTTP client (`kixel-ai/snek#953`, extending with GCS/Azure auth headers if needed by existing archive configs), deleting Rust `object_store` from `moq-archive` and `moq-cli`.
3. **`moq-hls` & `moq-webrtc` native Rattle HTTP + UDP I/O:** Wire `rattle/moq_hls_{export,import}` and `rattle/moq_webrtc` + `kodecs-webrtc` onto native Rattle HTTP/1.1+HTTP/2 (`#953`) and native Rattle UDP sockets (`moq-dev/web-transport#756`, `kixel-ai/snek#955`/`#961`), deleting `axum`, `reqwest`, and Tokio shells.
4. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, end-to-end auth/HLS/archive/WHIP/WHEP interop tests, and `just ci`.

Public API: none (published `crates.io` crates continue via `mir2rs`; HTTP/wire formats unchanged). Wire: none.

## Role

- advice - native Rattle HTTP/S3/JSON/`rind-c` integration and `mir2rs` cutover

## Waiting

- kixel-ai/snek: land shared `rind-c` TLS/JWT wrapper (`#952`), native Rattle HTTP/1.1+HTTP/2/WebSocket/S3 SigV4 (`#953`), and JSON/TOML schema support (`#957`). Check that `#952`, `#953`, and `#957` are closed and published in the pinned `snek` release.

## Required

- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - Stage 1 `rattle/moq_auth` decision core
- [Rewrite archive, HLS, WebRTC, RTMP, RTSP, and SRT gateway cores in native Rattle](/quest/0.24/rattle-gateways/README.md) - `0.24` Rattle gateway cores that this quest wires onto native Rattle I/O

## Hosts

- linux - `snek prove --check`, MIR upload check, and integration suites run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
