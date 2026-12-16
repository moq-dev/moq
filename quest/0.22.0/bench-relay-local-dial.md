# [S] Dial 127.0.0.1 and disable QUIC WebSocket fallback in local relay benchmarks

## Goal

Keep DNS resolver thread storms and WebSocket fallback races out of local relay benchmarks in `bench/relay.sh` across all five local transports (`quic`, `ws`, `wss`, `tcp`, `tls`), record generator dial settings in benchmark provenance, and verify generator logs and sampled thread counts across the `chat` ramp and all transport cases.

## Plan

Context: the join-storm comparison ([moq-dev/moq#11540](https://github.com/moq-dev/moq/pull/11540)) recorded 479 failed WebSocket dials and 502 generator threads in a QUIC `chat` round because `bench/relay.sh` dialed `localhost` against `127.0.0.1`-bound listeners, triggering `Candidates::resolve` `spawn_blocking` `getaddrinfo` storms per viewer and racing WebSocket fallbacks. Six pilots dialing `127.0.0.1` with fallback disabled held the generator to 65 threads on the same 64-CPU host.
Decided 2026-12-15 (maintainer, `/quest-import`): ✅ switch `relay_url` to `127.0.0.1` for all five local transports (`quic`, `ws`, `wss`, `tcp`, `tls`) rather than QUIC-only, and disable WebSocket fallback for `quic`.

- **Local dial URL and flags (`bench/relay.sh`)**: update `relay_url` to emit `127.0.0.1` instead of `localhost` for `quic`, `ws`, `wss`, `tcp`, and `tls` (matching the `127.0.0.1`-bound listeners in `relay_config`), and pass `--connect-websocket-enabled=false` in `run_workload` when `TRANSPORT == quic`. Keep the join rate and `--connect-tls-insecure` behavior unchanged.
- **Provenance (`bench/metadata.py` and/or per-workload `summary.json`)**: record the generator target host and dial flags (including TLS and WebSocket fallback flags) in benchmark provenance so paired base/current runs prove identical generator settings.
- **Unit coverage (`bench/relay.test.py`, `rs/xtask/src/harness.rs`)**: extend `bench/relay.test.py` to cover URL, TLS, and WebSocket flag construction across all five transports (`quic`, `ws`, `wss`, `tcp`, `tls`). Note that `rs/xtask/src/harness.rs` generates `localhost.crt` with `subjectAltName=DNS:localhost` (no `IP:127.0.0.1`), which works under `--connect-tls-insecure` and `rustls` IPv4 `ServerName`; optionally add `IP:127.0.0.1` to the SAN for hygiene.
- **Verification**: run a real local `chat` ramp benchmark and inspect generator logs (`load.log`) and sampled generator thread counts (`host.jsonl` / `summary.json`) to confirm bounded generator threads and zero failed WebSocket dials, and verify all five transport cases work against `127.0.0.1`.

Public API: none. Wire: none.

## Closes

- [#12081](https://github.com/moq-dev/moq/issues/12081)
