# [M] Cache recomputed hot-path values in kongest BBR3, pacer, and CUBIC

## Goal

`rs/kongest` makes identical congestion-control decisions (zero behavioral drift on lockstep tests and `cc-sim` scorecards) with fewer instructions per packet and ACK across BBR3, KBR, the pacer, and CUBIC, measured before and after with a `swole` benchmark in `rs/kongest` and `just bench-kuic count`.

Non-goals: public API or wire changes; changing any controller decision; BBR3 token-bucket burst filtering ([Reject token-bucket burst inflation in BBR3 bandwidth estimates](/quest/0.24/bbr3-probe-burst-estimate.md)); pacer burst-sizing policy ([Align kongest pacer bursts with BBR3 send_quantum and check relay MAX_ACK_ONLY and Dedup bounds](/quest/0.24/perf/quic-pacer-quantum-alignment.md)).

## Plan

Imported 2026-12-23 from [moq-dev/moq#13361](https://github.com/moq-dev/moq/issues/13361).

Calibration note: the headline reductions cited in [#13361](https://github.com/moq-dev/moq/issues/13361) (16% to 30% fewer instructions for BBR3/KBR and 5% to 17% for CUBIC over 10,000 packets at 1 to 64 packets per ACK under `swole sim`) come from a separate port and are unmeasured in `rs/kongest`, while inside `kuic`'s full connection benchmarks with BBR3 the expected median gain is ~1%. Per [the perf epic](/quest/0.24/perf/README.md), measure first and keep only changes that show a real reduction without adding fragile complexity.

### Step 1: Add a `swole` benchmark in `rs/kongest`

`rs/kongest` currently has no `[[bench]]` target (`rs/kongest/src/bbr3/bench.rs` and `rs/kongest/src/gcc/bench.rs` are `#[ignore]` `cpu_time` tests).

- Add `swole = { workspace = true }` to `[dev-dependencies]` in `rs/kongest/Cargo.toml` and register a workspace-unique `[[bench]]` target (for example `name = "kongest_controllers"`, `harness = false`, under `rs/kongest/benches/kongest_controllers.rs`) so `bench/targets.py` picks it up automatically.
- Benchmark BBR3 (`bbr3::Config::default()`), KBR (`bbr3::Config::kbr()`), and CUBIC (`cubic::Config::default()`) driving 10,000 packets across a simulated bottleneck, sweeping ACK batch sizes from 1 to 64 packets per ACK and exercising `on_sent`, `on_ack`, and `pace`. Keep fixture setup outside timed calls.
- Record baseline instruction counts with `nix run .#swole -- sim -- -p kongest --bench kongest_controllers` before making any hot-path edits.

### Step 2: Cache recomputed values and trim hot-path work

Port each optimization by hand while keeping controller decisions identical:

- **BBR3 / KBR (`rs/kongest/src/bbr3/mod.rs`)**:
  - Keep the ACK's `Sample` in a local in `Bbr3::on_ack` (`bbr3/mod.rs:2330-2377`) and pass it by reference into `update_model_and_state` and its helper steps instead of reloading `Option<Sample>` through `self.rs` / `self.ack_rs` (`bbr3/mod.rs:460-463, 829, 874, 1005, 1055, 1114, 1208, 1227, 1328, 1390, 1430, 1443, 1494, 1517, 2066, 2093, 2135, 2348-2357`). Check every out-of-ACK reader (such as `handle_inflight_too_high` via `on_loss` at `bbr3/mod.rs:1890, 1913`) so state that must persist across callbacks stays intact.
  - Cache the `max_ack_delay.as_secs_f64() * self.max_bw` product for `update_offload_budget` (`bbr3/mod.rs:1668-1670`), recomputing only when `self.max_bw` or `self.max_ack_delay` changes (`update_max_bw`, `on_ack_frequency_update` at `bbr3/mod.rs:2495-2501`, or any `self.max_bw` reset). Leave `offload_budget_at(quantum, max_bw)` (`bbr3/mod.rs:1673-1682`) computing from its `max_bw` argument, because `probe_inflight` (`bbr3/mod.rs:2042-2046`, verified by tests at `bbr3/mod.rs:7813-7835`) calls it with `aged_max_bw`, not `self.max_bw`.
  - Cache the whole-byte pacing rate (`self.pacing_rate.round() as u64`, currently recomputed on every `Bbr3::pace` at `bbr3/mod.rs:2519` and `metrics` at `bbr3/mod.rs:2550`) whenever `pacing_rate` updates (`set_pacing_rate_with_gain`, `init_pacing_rate_from_rtt`, and idle restart).
- **Pacer (`rs/kongest/src/pacer.rs`)**:
  - Use 64-bit division instead of 128-bit division in `Speed::earned` (`pacer.rs:51-54`) and `Speed::until` (`pacer.rs:57-62`) whenever the operands fit in `u64`, with an overflow fallback to `u128` for extreme rates or durations.
  - Cache the burst capacity from `rate_capacity(rate, mtu)` in `delay_at_rate` (`pacer.rs:219-227`, which currently executes two `u128` divisions on every `pace` call even when `(rate, mtu)` is unchanged) alongside the whole-byte pacing rate until `(rate, mtu)` changes, mirroring `last_window_inputs` (`pacer.rs:21, 165-173`).
- **`MaxFilter` (`rs/kongest/src/bbr3/max_filter.rs`)**:
  - Update `self.samples` elements in place in `update_max` (`max_filter.rs:60-80`) and `subwin_update` (`max_filter.rs:97-126`) instead of rebuilding the `[MaxSample; 3]` array on each branch.
  - Preserve the Verus specifications (`#[cfg_attr(verus_keep_ghost, verus_spec(...))]`) on `MaxFilter` (`max_filter.rs:48-59, 84-96`) and `rs/kongest/src/pacer/bucket.rs`.
- **CUBIC (`rs/kongest/src/cubic.rs`)**:
  - In `Cubic::on_ack` (`cubic.rs:244-249`), `on_acked` (`cubic.rs:109-175`) recomputes `w_cubic(t + rtt, current_mtu)` and `w_est(t, rtt, current_mtu)` (`cubic.rs:138-145`) for every packet in the ACK batch even though `now`, `rtt`, `ca_start_time`, `w_max`, `k`, and `current_mtu` stay constant across packets once in congestion avoidance. Compute the curves once per ACK, initializing or invalidating cleanly when a packet transitions out of slow start or first initializes `recovery_start_time` (`cubic.rs:124-136`).
- **Cold hints**:
  - Mark rare paths `#[cold]` (currently unused in `rs/kongest/src/`), such as persistent congestion, spurious-loss undo, MTU updates, ProbeRTT transitions, and `u128` overflow fallbacks.

### Step 3: Verification and invalidation checks

The main risk is stale cached values after any input changes (`max_bw`, `max_ack_delay`, `pacing_rate`, `smss`/`mtu`, `recovery_start_time`, `w_max`, `k`, or `Cubic::on_spurious_loss` restoring `pre_congestion_state` at `cubic.rs:261-266`).

- **Lockstep equivalence**: add deterministic unit tests (including randomized call sequences across sends, 1 to 64 packet ACKs, losses, persistent congestion, spurious-loss undo, CE marks, MTU updates, ACK-frequency updates, and idle restarts) checking that cached outputs (`window`, `pace`, `burst`, `metrics`, `needs_dense_acks`) match uncached recomputation identically.
- **`cc-sim` scorecard**: run `just bench-cc` (`cargo run --release --locked --manifest-path bench/cc-sim/Cargo.toml`) before and after and verify identical scorecards.
- **Instruction counts**:
  - Compare `nix run .#swole -- sim -- -p kongest --bench kongest_controllers` before and after across BBR3, KBR, and CUBIC (1 to 64 packets/ACK).
  - Run `nix develop --command just bench-kuic count` against the merge-base per `rs/kuic/AGENTS.md` (required because `kuic` runs `kongest` per packet) and record the table in `## Validation`.
- **Formal proofs**:
  - Run Verus (`nix develop .#verus --command just rs verify`, covering `rs/kongest/verify/Cargo.toml` for `pacer/bucket.rs` and `bbr3/max_filter.rs`).
  - Run Kani (`cargo-kani -p kongest`, covering `rs/kongest/src/bbr3/proofs.rs`, `rs/kongest/src/pacer/proofs.rs`, and `rs/kongest/src/rate/proofs.rs`; update `Pacer` literal construction in `pacer/proofs.rs:14-24` if new fields are added).

### Coordination and ordering

- [Reject token-bucket burst inflation in BBR3 bandwidth estimates](/quest/0.24/bbr3-probe-burst-estimate.md) edits `rs/kongest/src/bbr3/mod.rs` (`update_max_bw`, `aged_bw_filter`, `raise_bw_delay`). Non-blocking, but avoid running both concurrently on `bbr3/mod.rs`; whichever lands second must keep `max_bw` / `offload_budget` cache invalidation and `bbr3/proofs.rs` aligned.
- [Align kongest pacer bursts with BBR3 send_quantum and check relay MAX_ACK_ONLY and Dedup bounds](/quest/0.24/perf/quic-pacer-quantum-alignment.md) changes `Pacer::rate_capacity` (`rs/kongest/src/pacer.rs:266-281`) and `Bbr3::burst()`. Non-blocking, but avoid running both concurrently on `pacer.rs`; if burst sizing changes first, key the pacer's capacity cache on its updated inputs.

Public API: none. Wire: none.

## Closes

- [#13361](https://github.com/moq-dev/moq/issues/13361)

## Related

- [Reject token-bucket burst inflation in BBR3 bandwidth estimates](/quest/0.24/bbr3-probe-burst-estimate.md) - overlaps in `rs/kongest/src/bbr3/mod.rs` (`update_max_bw`, `aged_bw_filter`, `raise_bw_delay`)
- [Align kongest pacer bursts with BBR3 send_quantum and check relay MAX_ACK_ONLY and Dedup bounds](/quest/0.24/perf/quic-pacer-quantum-alignment.md) - overlaps in `rs/kongest/src/pacer.rs` (`rate_capacity`) and `Bbr3::burst`
