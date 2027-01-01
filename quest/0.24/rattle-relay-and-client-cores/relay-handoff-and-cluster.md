# [M] Graduate moq_relay handoff, cluster rotation, admission, and drain cores into native Rattle

## Goal

Graduate `kixel-ai/snek`'s proven `#![never_panics]` `#![total]` `rattle/{moq_relay,moq_handoff,moq_rotate,moq_drain}` crates (zero-downtime `Giver`/`Taker` socket handoff with linear socket/connection ownership, cluster link rotation and bounded local-network peer sets, admission/refusal/shutdown drain, and successor hang timeouts fixing `#13473`) into `moq-dev/moq/rattle/`, extend them to cover `rs/moq-relay`'s remaining pure logic (`limits`, `nodes`, `refusals`, `cache` governor policy, `config` validation, Prometheus text exposition), cut `rs/moq-relay` over via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`), and delete the superseded hand-written Rust relay orchestration modules.

Non-goals: replacing `moq-relay`'s Tokio/`io_uring`/Axum server binary shell here (assembled as a pure native Rattle binary in [native-relay-binary.md](/quest/parked/rattle-native-exit/native-relay-binary.md)); breaking `rs/moq-relay` CLI flags, config schema, or HTTP/metrics endpoints.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ graduate `kixel-ai/snek`'s proven `moq_relay`/`moq_handoff`/`moq_rotate`/`moq_drain` shadow ports into `moq-dev/moq` and move all pure `rs/moq-relay` orchestration into native Rattle in `0.24` so the native Rattle relay binary in `parked/rattle-native-exit/` drops directly onto already-shipped, production-tested Rattle crates (rejected: waiting until the native `io_uring` binary lands before graduating relay orchestration proofs).

### Steps

1. **Import and reconcile `rattle/{moq_relay,moq_handoff,moq_rotate,moq_drain}`:**
   - Copy all four crates from `kixel-ai/snek/rattle/` into `moq-dev/moq/rattle/`, dropping `snek`-only `[oracle]`/`parity` harnesses and migrating `generated/moq_relay/tests/handoff.rs` `klaw` schedules and unique `parity/moq_relay` cases into permanent `rs/moq-relay` tests.
   - Reconcile all post-pin `rs/moq-relay` changes (`handoff.rs`, `cluster.rs`, `shutdown.rs`, `connection.rs`, `limits.rs`, `nodes.rs`, `refusals.rs`, `cache.rs`, `config.rs`, `internal/metrics.rs`) into `.rt` sources, `specs/`, and `proofs/`.
   - Retire redundant `rs/moq-relay/verify/` Verus proofs once 64-bit Rattle MIR proves every corresponding invariant.
2. **Cut `rs/moq-relay` over and delete hand-written Rust orchestration:**
   - Add std-only zero-`build-dep` `rs/moq-relay/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), route `rs/moq-relay/src/{handoff,cluster,shutdown,connection,limits,nodes,refusals,config}` through `rattle/moq_relay`, and delete the superseded Rust modules.
   - Document proven-vs-tested trust boundaries in `rs/moq-relay/README.md`.
3. **Verify & retire `snek` shadow ports:**
   - Run `snek prove --check`, `snek upload`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-relay`, `just bench-relay` (confirming zero throughput/RSS regression), `just api-diff --deny`, and `just ci`, and notify `kixel-ai/snek` to retire its frozen `moq_relay` / `moq_handoff` / `moq_rotate` / `moq_drain` shadow ports.

Public API: none. Wire: none.

## Role

- advice - native Rattle graduation, 64-bit MIR proofs, and `mir2rs` cutover

## Related

- [Assemble and cut over native Rattle moq-relay server binary](/quest/parked/rattle-native-exit/native-relay-binary.md) - assembles the standalone native Rattle relay binary over these crates
- [Spike: single thread-per-core accept shell for moq-relay](/quest/0.23.x/relay-single-worker-shell-spike.md) - transitional `0.23.x` Rust accept shell superseded by native Rattle relay

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
