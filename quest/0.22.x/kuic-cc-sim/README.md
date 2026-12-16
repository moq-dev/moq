# Benchmark and harden kuic congestion control under bufferbloat

## Goal

`kuic`'s BBR3 congestion controller is benchmarked head-to-head against `moq-noq-proto` and `quinn-proto` (plus vanilla BBR3 ablations) on deterministic, zero-random-loss bufferbloat simulations covering bulk transfers, app-limited live media (`ProbeRTT` skip), and simulcast rendition recovery (probing). Any verified `kuic`/`kongest` congestion-control bugs uncovered are fixed, reproducible metrics are committed in `bench/cc-sim/README.md`, and fast `kuic`-internal A/B guards run in Nightly `just rs quic-sim`.

Non-goals: public API or wire format changes, gating the `0.22.0` cut, vendoring Cloudflare `quiche` / BoringSSL, running the `0.24` realtime GCC/SCReAM bake-off, or adding random-packet-loss benchmarks.

## Plan

External QUIC comparison dependencies (`moq-noq-proto`, `quinn-proto`) live in a standalone `[workspace]`-isolated crate under `bench/cc-sim/` (matching `bench/fanout/`), so they never enter the root `Cargo.lock`, `rs/Cargo.nix`, `workspace-hack`, or `cargo-deny`. `bench/cc-sim/` stays an on-demand local tool (`just bench-cc`), while regression protection in Nightly `just rs quic-sim` runs exclusively through zero-extra-dep tests in `rs/kuic/src/tests/probe.rs` using a private `_`-prefixed `kongest` feature so `just api-diff` stays untouched.

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10983](https://github.com/moq-dev/moq/issues/10983)): ✅ drop Cloudflare `quiche` from `bench/cc-sim/` (rejected: vendoring a patched `quiche` copy with ~80 `Instant::now()` edits plus BoringSSL/`cmake` for a local benchmark).

Public API: none. Wire: none.

## Related

- [Probe up to a target bitrate](/quest/parked/probe/README.md) - native probing design and remaining end-to-end browser/relay follow-ups
- [Vendored code has every upstream fix it needs](/quest/0.22.x/vendor-sync/README.md) - its quinn run is the recurring upstream `quinn`, `quinn#2481`, Linux BBRv3, and QUICHE BBR3 sync
- [Prove implicit invariants in kuic and kongest, and retire ReceiveCredit.tla](/quest/0.22.0/formal-invariants/quic-and-congestion.md) - formal arithmetic and state invariants for `kuic` and `kongest`
- [Realtime uplink congestion control](/quest/0.24/quic-realtime.md) - deferred teleoperation delay-based uplink bake-off (out of scope here)
