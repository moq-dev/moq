# [M] Expose a curated native Rattle client runtime facade for downstream binaries

## Goal

Define and expose a curated, pinned native Rattle `[external]` MoQ client runtime facade (`rattle/moq_client` built over `moq_host`, `moq_reconnect`, `moq_json`, `moq_mux_catalog`, `hang_catalog`, and `[external]` `moq-dev/kuic` + `rind-c`) shared by both the native `moq` CLI and downstream zero-Rust Rattle binaries (such as [moq-dev/demos#190](https://github.com/moq-dev/demos/pull/190)), with explicit ownership, shutdown, cancellation, and wire-compatibility contracts, and prove zero-Rust downstream native binary consumption via an isolated offline external-consumer smoke test.

Non-goals: re-exporting internal `rattle/*` crates wholesale; maintaining a duplicate `kio`/`kuic` stack inside `moq-dev/moq` (consume `kio`/`kuic` from `moq-dev/kuic` per [extract-kuic-repo](/quest/0.24/extract-kuic-repo/README.md)); exposing hardware GPU/media encoder producers here (tracked in [downstream-rattle-media-producers.md](/quest/parked/rattle-native-exit/downstream-rattle-media-producers.md)); migrating `moq-dev/demos` itself.

## Plan

Imported 2027-01-01 from [moq-dev/moq#15201](https://github.com/moq-dev/moq/issues/15201).

Decided 2027-01-01 (maintainer, `/quest-import` of `#15201`): ✅ plan `[M]` in `quest/parked/rattle-native-exit/` exposing a deliberately curated native Rattle `[external]` client runtime facade shared by both `moq` CLI and downstream Rattle binaries (rejected: re-exporting every internal `rattle/*` crate wholesale; forcing downstream binaries to keep Rust `moq-tokio`/`moq-net` or vendor local checkouts).

### Steps

1. **Specify the curated `rattle/moq_client` `[external]` surface and contracts:**
   - Expose a minimal, versioned native Rattle API covering downstream publisher/subscriber needs without leaking internal crate layout:
     - Session, origin, broadcast, track, demand, path/prefix, identity, timescale, and timestamp handles (over `rattle/moq_host` and `rattle/moq_reconnect`).
     - Hosted QUIC/WebTransport dial/connect, TLS/redacted-URL configuration, and structured logging over `[external]` `moq-dev/kuic` (`kuic`, `kuic-sock`, `kio` clocks/intervals/waits) + `rind-c` (`kixel-ai/snek#952`).
     - JSON snapshot producer/consumer (`rattle/moq_json`) and catalog/timebase/codec-config helpers (`rattle/moq_mux_catalog`, `rattle/hang_catalog`).
   - Document and enforce explicit ownership, shutdown, cancellation, and error-propagation rules: every spawned task, connection, route, and subscription has an explicit terminal path across cancel, close, and reconnect; no hidden `moq-*` dependency cycle; wire compatibility with the active MoQ release verified end to end.
2. **Share the facade with `moq` CLI and publish pinned `[external]` metadata:**
   - Have `rattle/moq_cli_bin` ([native-cli-bench-shaper-binaries.md](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md)) consume `rattle/moq_client` directly so the downstream surface is dogfooded in-repo rather than a separate wrapper.
   - Publish/pin the `[external]` package manifest and verified MIR artifacts (`snek prove --check`, `snek upload`) so downstream repositories consume `rattle/moq_client` without local `moq` checkouts or Cargo/Rust.
3. **Prove zero-Rust downstream consumption:**
   - Add an isolated offline external-consumer smoke test (temporary downstream Rattle project pinned only to the published `[external]` facade and `moq-dev/kuic`, with zero Rust/Cargo in the build) that compiles a standalone native Rattle publisher/subscriber binary, exercises broadcast/track/JSON/catalog flow, cancellation, reconnect, and clean shutdown, and interoperates against a current `moq-relay` release.
   - Run `snek prove --check`, `just test interop --changed origin/main`, and `just ci`.

Public API: additive (curated native Rattle `[external]` client facade). Wire: none.

## Role

- advice - curated native Rattle client facade design, ownership contracts, and zero-Rust downstream verification

## Waiting

- kixel-ai/snek: land hosted `mir2llvm` `[foreign]` linking (`#869`), hosted Linux/macOS networking syscalls (`#930`, `#955`), `rind-c` TLS wrapper (`#952`), and stable pinned `[external]` package consumption. Check that `#869`, `#930`, `#952`, and `#955` are closed and pinned `[external]` resolution works in the pinned `snek` release.
- moq-dev/web-transport: land native Rattle `kuic`, `kuic-sock`, `kio`, and `kuic-crypto` (`moq-dev/web-transport#755`–`#757`) in `moq-dev/kuic`. Check that `#755`–`#757` are closed and exposed for `[external]` consumption.

## Closes

- [#15201](https://github.com/moq-dev/moq/issues/15201)

## Required

- [Rewrite relay orchestration, client reconnect/dialer, shaper, bench, and CLI cores in native Rattle](/quest/0.24/rattle-relay-and-client-cores/README.md) - `0.24` pure Rattle reconnect, dialer, and client cores
- [Rewrite moq-mux, hang, moq-msf, moq-json (JS), and moq-stats cores in native Rattle](/quest/0.24/rattle-mux/README.md) - `0.24` pure Rattle catalog, mux, and JSON cores
- [Extract kuic stack into moq-dev/kuic (renamed from moq-dev/web-transport)](/quest/0.24/extract-kuic-repo/README.md) - upstream `moq-dev/kuic` repository owning `kio` and `kuic`

## Related

- [Compile moq-cli, moq-bench, and moq-shaper as cross-platform native Rattle binaries](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md) - co-consumer of the shared `rattle/moq_client` facade
- [moq-dev/demos#190](https://github.com/moq-dev/demos/pull/190) - downstream zero-Rust Rattle consumer plan

## Hosts

- linux - primary proving, `mir2llvm` hosted builds, and offline external-consumer verification (`x86_64` and `aarch64`)
- x86_64
- aarch64
