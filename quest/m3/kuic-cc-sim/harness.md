# [M] Build deterministic cross-stack bufferbloat CC simulator in bench/cc-sim

## Goal

A standalone, deterministic, zero-random-loss bufferbloat simulator in `bench/cc-sim/` (isolated from the root Cargo workspace) drives `kuic`, `moq-noq-proto`, `quinn-proto`, and Cloudflare `quiche` across the same virtual clock and `kuic::sim::Link` (`Bottleneck`) FIFO queue on bulk, app-limited (`ProbeRTT` skip), and simulcast-probing workloads, producing a reproducible comparison report in `bench/cc-sim/README.md` via an on-demand `just bench-cc` recipe.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`):
- ✅ Cross-stack bufferbloat simulation + app-limited metrics + uncovered CC bug fixes (rejected: pulling upstream `quinn`/BBR3 sync ahead of `0.22.0`; internal `kuic`/`kongest` ablations only; Drop).
- ✅ Non-blocking in `m3`, so `0.22.0` ships if ready first and CC fixes land in `0.22.x` (rejected: gating the `0.22.0` cut).
- ✅ Deterministic sans-IO simulation only in a standalone `bench/cc-sim/` crate (rejected: adding a real-socket `moq-shaper` cross-check; real-socket `moq-shaper` only).
- ✅ Keep `bench/cc-sim/` on-demand with a committed metrics report, not in the merge gate or Nightly CI (rejected: running `bench/cc-sim/` in Nightly CI; one-off spike deleting the external harness).

Implementation guidance:
- **Workspace isolation**: Create `bench/cc-sim/Cargo.toml` with its own `[workspace]` table (matching `bench/fanout/*/Cargo.toml`) so external crates (`moq-noq-proto = "1.3.5"`, `quinn-proto = "0.11"`, Cloudflare `quiche` latest stable) and BoringSSL never touch the root `Cargo.lock`, `nix/Cargo.nix`, `workspace-hack`, or `cargo-deny`. Use `cmake`, `cc`, and `perl` from the existing Nix dev shell to build `quiche`.
- **Internal ablation toggles (private feature)**: Depend on local `rs/kuic` (`sim`) and `rs/kongest` (`_ablation`). Gate the new `kongest::bbr3::Config` ablation setters (disabling app-limited `ProbeRTT` skipping and aged app-limited bandwidth estimation) behind a private `_`-prefixed feature (`_ablation`, matching `kuic`'s `_quiesce` pattern) rather than `lab`, because `just api-diff` checks every non-`_`-prefixed feature as public API.
- **Shared bottleneck, virtual clock, and deterministic seeding**:
  - Drive every stack across the same `kuic::sim::Link::transmit` FIFO queue (mapping `kio::clock::Instant` to `std::time::Instant` via a shared epoch offset so `kuic`'s `sim` surface needs no new public methods).
  - **Virtual clock for `quiche`**: Cloudflare `quiche` reads `std::time::Instant::now()` inside `recv`, `send`, and `on_timeout`, which would misrepresent RTT and recovery timers on a fast-forwarded sim clock. Drive `quiche` through a pinned benchmark-only build/patch inside `bench/cc-sim/` that routes its clock to the simulator's virtual clock, and verify its observed RTT matches the configured link delay; if patching `quiche` proves disproportionately heavy, defer the `quiche` rows explicitly and file a follow-up instead of publishing host-clock numbers.
  - **Seeded BBR RNG across external stacks**: `moq-noq-proto` 1.3.5 and `quinn-proto` 0.11 seed BBR probe-cycle RNG from thread entropy by default. Seed both from the sweep seed via their config hooks or, where none exists, a pinned benchmark-only fork that `bench/cc-sim/` depends on directly (`just check` rejects any tracked `[patch]`), and verify with a replay check that re-running the same seed yields identical metrics for every included stack.
- **Stacks and controllers compared** (same path MTU, handshake completed before measurement, `loss = 0.0` everywhere):
  - `kuic`: BBR3 (default, probing on/off), BBR3 vanilla ablations (`ProbeRTT` skip off, aged estimate off), and CUBIC.
  - `moq-noq-proto` `1.3.5` (what `0.21` shipped): BBR3 and CUBIC.
  - `quinn-proto` `0.11`: CUBIC and BBRv1.
  - Cloudflare `quiche`: CUBIC and BBRv2.
- **Zero-random-loss bufferbloat workloads** (fixed seed sweep over `kuic::sim::Link::transmit` with `loss = 0.0` and virtual clock):
  1. **Bulk bufferbloat matrix**: drop-tail FIFO queues at 1x, 4x, 16x, and 64x BDP, RTT sweep (20 ms, 40 ms, 100 ms, 200 ms), capacity step-down/step-up (`4 Mbps -> 1 Mbps -> 4 Mbps`), and coexistence beside a competing CUBIC upload. For the optional ECN/CE-marking row, forward `Link::transmit`'s `marked: bool` into each stack's receive-side ECN codepoint and mark any stack lacking receive-side ECN injection as `N/A`. Report goodput utilization, p50/p95/p99 queuing delay, tail drops, step convergence time, and fairness share.
  2. **App-limited live media (`ProbeRTT` skip proof)**: 30 fps keyframed stream (2 Mbps average, 50 KB keyframes every 2 s, 400 ms playout deadline, one unidirectional stream per 2 s group matching `rs/kuic/src/tests/probe.rs`) over a 2.5 to 4 Mbps bufferbloated link for 60 s, plus a shared-congested-queue control verifying `kuic` still enters `ProbeRTT` when RTT stays elevated after congestion. Report p50/p99/max frame delay, frames past deadline, `ProbeRTT` entry count (where observable), and standing queue depth.
  3. **Simulcast rendition recovery (probing proof)**: multi-rung simulcast ladder (e.g. 250 kbps, 1 Mbps, 2.5 Mbps, 4 Mbps) over a bufferbloated link stepping `4 Mbps -> 500 kbps -> 4 Mbps`, alone and beside a competing CUBIC or BBR bulk upload. Drive rung selection from each stack's bandwidth estimate where exposed; for stacks without a bandwidth-estimate API, report delivery rate and `cwnd / rtt` proxies alongside explicit `N/A` notes so every row is honest. Report time to step down, time to recover the top rung (or stuck), probe byte overhead, p99 frame delay, and competitor fairness.
- **Deliverables**:
  - `bench/cc-sim/` crate plus an on-demand `just bench-cc` recipe (never wired into `just ci`, the merge queue, or Nightly).
  - Initial reproducible scorecard in `bench/cc-sim/README.md` (exact command, pinned crate versions, seeds, markdown tables, and a bullet-note stub of headline metrics for release notes without drafted marketing prose), linked from `bench/README.md`.

Public API: none (`kongest::bbr3::Config` ablation toggles live behind a private `_ablation` feature excluded from `just api-diff`). Wire: none.
