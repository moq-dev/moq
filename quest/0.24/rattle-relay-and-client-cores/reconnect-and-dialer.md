# [M] Graduate moq_reconnect and dialer/failover cores from kixel-ai/snek into native Rattle

## Goal

Graduate `kixel-ai/snek`'s proven `#![never_panics]` `#![total]` `rattle/{moq_reconnect,moq_dial,moq_dialer,moq_redial}` crates (backoff windows, credential-ask linear tokens, two-session GOAWAY handover, loop detection, scheme/host/pin redirect guards, and no-busy-loop termination proofs) into `moq-dev/moq/rattle/`, reconcile post-pin drift across `rs/moq-net/src/reconnect/` and `rs/moq-tokio/src/{connect,failover,source}` (including `0.23.x/reconnect-retry-from-startup.md`, `0.24/connection-credential-switch.md`, and `0.24/handover-outbound-announce-sync.md` if landed), cut `rs/moq-net` and `rs/moq-tokio` over via `snek`/`mir2rs`, and delete the hand-written Rust reconnect/failover/dialer state machines.

Non-goals: replacing DNS/mDNS or TCP/QUIC/WS socket I/O loops here (handled in [native-cli-bench-shaper-binaries.md](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md)); breaking `rs/moq-net` or `rs/moq-tokio` public APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ graduate `kixel-ai/snek`'s proven `moq_reconnect`/`moq_dial`/`moq_dialer`/`moq_redial` shadow ports directly into `moq-dev/moq` so client reconnect, failover, and credential-rotation policy runs on one proven Rattle core shared across Rust (`mir2rs`), JS (`snek js`), and native Rattle binaries (rejected: leaving reconnect/failover state machines in hand-written Rust).

### Steps

1. **Import and reconcile `rattle/{moq_reconnect,moq_dial,moq_dialer,moq_redial}`:**
   - Copy all four crates from `kixel-ai/snek/rattle/` into `moq-dev/moq/rattle/`, dropping `snek`-only `[oracle]`/`parity` entries and migrating unique regression vectors and `klaw` schedule tests from `parity/reconnect` into permanent `rs/moq-net` / `rs/moq-tokio` tests.
   - Reconcile all post-pin changes in `rs/moq-net/src/reconnect/` and `rs/moq-tokio/src/{connect,failover,source}` (including `moq_net::reconnect::Mode` from `#14819`, startup retries, credential switching, and outbound announce sync on handover).
2. **Cut `rs/moq-net` and `rs/moq-tokio` over and delete hand-written Rust:**
   - Route `rs/moq-net/src/reconnect/` and `rs/moq-tokio/src/{connect,failover,source}` policy logic through the generated Rattle cores (`snek rs emit` + `snek rs materialize` / `snek rs verify-package`), deleting the superseded Rust state machines.
   - Document proven-vs-tested trust boundaries in `rs/moq-net/README.md` and `rs/moq-tokio/README.md`.
3. **Verify & retire `snek` shadow ports:**
   - Run `snek prove --check`, `snek upload`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-net`, `just rs fast moq-tokio`, `just api-diff --deny`, and `just ci`, and notify `kixel-ai/snek` to retire its frozen `moq_reconnect` / `moq_dial*` / `moq_redial` shadow ports.

Public API: none. Wire: none.

## Role

- advice - native Rattle graduation, 64-bit MIR proofs, and `mir2rs` cutover

## Related

- [Shrink rs/moq-tokio to a thin optional crates.io Rust-Tokio adapter](/quest/0.24/rattle-relay-and-client-cores/moq-tokio-thin-adapter.md) - downstream `moq-tokio` thinning after reconnect/dialer moves to Rattle

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
