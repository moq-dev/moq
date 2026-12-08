# Benchmark and harden kuic congestion control under bufferbloat

## Goal

`kuic`'s BBR3 congestion controller is benchmarked head-to-head against `moq-noq-proto`, `quinn-proto`, and Cloudflare `quiche` (plus vanilla BBR3 ablations) on deterministic, zero-random-loss bufferbloat simulations covering bulk transfers, app-limited live media (`ProbeRTT` skip), and simulcast rendition recovery (probing). Any verified `kuic`/`kongest` congestion-control bugs uncovered are fixed, reproducible metrics are committed in `bench/cc-sim/README.md`, and fast `kuic`-internal A/B guards run in Nightly `just rs quic-sim`.

Non-goals: public API or wire format changes, gating the `0.22.0` cut, running the deferred `m5` realtime GCC/SCReAM bake-off, or adding random-packet-loss benchmarks.

## Plan

External QUIC comparison dependencies (`moq-noq-proto`, `quinn-proto`, Cloudflare `quiche` / BoringSSL) live in a standalone `[workspace]`-isolated crate under `bench/cc-sim/` (matching `bench/fanout/`), so they never enter the root `Cargo.lock`, `nix/Cargo.nix`, `workspace-hack`, or `cargo-deny`. `bench/cc-sim/` stays an on-demand local tool (`just bench-cc`), while regression protection in Nightly `just rs quic-sim` runs exclusively through zero-extra-dep tests in `rs/kuic/src/tests/probe.rs` using a private `_`-prefixed `kongest` feature so `just api-diff` stays untouched.

Public API: none. Wire: none.

## Related

- [Probe up to a target bitrate](/quest/m3/probe/README.md) - native probing design and remaining end-to-end browser/relay follow-ups
- [kuic has every quinn fix it needs](/quest/m3/vendor-sync/quinn.md) - recurring upstream `quinn`, `quinn#2481`, Linux BBRv3, and QUICHE BBR3 sync
- [Prove kongest congestion-controller arithmetic invariants with Kani](/quest/m3/formal-invariants/kongest-arithmetic-kani.md) - formal arithmetic and bound proofs for `kongest`
- [Prove kuic stream and recovery invariants with Kani and Verus](/quest/m3/formal-invariants/kuic-streams-and-recovery.md) - formal state invariants for `kuic`
- [Retire ReceiveCredit.tla with kla::live](/quest/m3/formal-invariants/retire-receive-credit-tla.md) - receive-credit and eviction invariants for `kuic` and `moq-net`
- [Realtime uplink congestion control](/quest/m5/quic-realtime.md) - deferred teleoperation delay-based uplink bake-off (out of scope here)
