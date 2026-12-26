# [S] Adopt vectored kodecs-rtmp::Io TX in moq-rtmp

## Goal

`moq-rtmp` adopts vectored `kodecs-rtmp::Io` TX so outgoing RTMP chunk headers and frame payloads are written directly from `Io`'s queued slices on vectored transports without copying into `Io`'s `outgoing` buffer, and a cancelled or partial write never loses or repeats bytes.

Non-goals: changing `moq-rtmp`'s public API or RTMP wire bytes; designing or modifying `kodecs-rtmp`'s API here (that lives upstream in `moq-dev/kodecs`); eliminating the per-viewer `FlvExport` (`rs/moq-mux/src/container/flv/export.rs`) and `TagReader` (`rs/moq-rtmp/src/flv.rs`) payload copies ahead of `kodecs-rtmp` (separate work if profiling warrants it).

## Plan

Decided 2026-12-24 (triage, `/quest-import` of [moq-dev/moq#13808](https://github.com/moq-dev/moq/issues/13808)): ✅ plan now as an `[S]` quest waiting on the published `kodecs-rtmp` release so the upstream `kodecs-rtmp` throughput quest has a tracked consumer here (rejected: closing and refiling when shipped; folding into a routine version bump).

Guidance:

1. **Dependency bump**: bump `kodecs-rtmp` from `0.6.0` (`Cargo.toml:131`) to the published release carrying vectored `Io` TX, regenerating `Cargo.lock` and `rs/Cargo.nix`. Upstream `moq-dev/kodecs` (`quest/m2/kodecs-rtmp-throughput.md`) settles the final `Io` TX shape, and `kodecs-rtmp-api-spike` is a second breaking change; take both in one bump if they ship together.
2. **Forward vectored writes on RTMP transports**:
   - Forward `poll_write_vectored` and `is_write_vectored` on both the `Plain` (`TcpStream`) and `Tls` (`tokio-rustls` 0.26.6 `TlsStream`, which implements `poll_write_vectored` and returns `is_write_vectored() == true`) arms of `Conn` (`rs/moq-rtmp/src/server.rs:232`) and `demux::Stream` (`rs/moq-relay/src/listener/demux.rs:186`), as well as `rs/moq-relay/src/web/rtmp.rs:42` and `rs/moq-relay/src/listener.rs:200` (matching `Receive` in `rs/moq-rtmp/src/receive.rs:101`).
3. **Wire TX (`rs/moq-rtmp/src/wire.rs:60-76`)**:
   - Update `Wire::owes` and `Wire::write` to drain `Io`'s queued outgoing slices with vectored writes (`AsyncWriteExt::write_vectored` / `poll_write_vectored`) and call `io.sent(n)` with the exact byte count written so partial writes and dropped futures remain cancel-safe (never losing or repeating bytes). Both shipped production transports (plain TCP and RTMPS/TLS) are vectored; custom non-vectored embedder `Stream` implementations still work cancel-safely through tokio's default `poll_write_vectored` without adding a separate coalescing scratch-buffer path.
   - Preserve `Wire::flush` (`unflushed` tracking and `io::ErrorKind::WriteZero` handling).
4. **Tests**:
   - Update tests inspecting `io.outgoing()` (`rs/moq-rtmp/src/server/test/{ingest,play,published}.rs` and `rs/moq-rtmp/src/wire/test.rs:143`) to the new `Io` TX slice API.
   - Add tests on `Conn` confirming both `Plain` (`TcpStream`) and `Tls` (`TlsStream`) report `is_write_vectored() == true` and dispatch vectored writes.
   - Add or extend tests in `rs/moq-rtmp/src/wire/test.rs` and `rs/moq-rtmp/src/server/test/published.rs` covering partial writes and mid-write cancellation across multi-slice chunk boundaries, verifying identical wire bytes and no lost or repeated bytes.

Public API: none (`kodecs-rtmp` stays internal to `moq-rtmp`). Wire: none.

## Waiting

- moq-dev/kodecs: a published `kodecs-rtmp` release after `0.6.0` ships vectored `Io` TX (upstream `quest/m2/kodecs-rtmp-throughput.md`). Check: `quest/m2/kodecs-rtmp-throughput.md` is gone from `moq-dev/kodecs`'s `main` and crates.io lists the release.

## Closes

- [#13808](https://github.com/moq-dev/moq/issues/13808)
