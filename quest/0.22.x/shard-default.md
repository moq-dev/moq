# [M] Shard the relay by default

## Goal

Flip `moq-relay`'s unset `runtime.workers` default from `"shared"` to `"auto"` (one single-threaded QUIC worker per core on Linux, with `"shared"` kept as the explicit opt-out and off-Linux default), once the skipped groups seen in worker mode on 2026-10-22 are explained or fixed.

Non-goals: enabling `runtime.pin` by default (stays opt-in, as every pinned process takes the same first cores); enabling `runtime.io_uring` by default; changing public Rust library APIs or wire formats.

## Plan

Decided 2026-12-21 (maintainer, `/quest-plan` following [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202)):

- ✅ Unpark from `quest/parked/` into `0.22.x`, drop the 1024-connection saturation gate, keep a clean verification/fix of the 2026-10-22 `tokio workers` skipped-groups note plus latency/CPU verification, and flip the Linux default `runtime.workers` from `"shared"` to `"auto"` (rejected: keeping the 1024-conn saturation gate; flipping without checking the skipped-groups caveat; also flipping `runtime.io_uring` on by default).

Decided 2026-12-21 (maintainer, repository audit): ✅ make it the default like Go's scheduler, one worker per core and unpinned, without waiting on a CPU or latency win (rejected: flipping only if p99 improves; parking the quest; pinning by default). [Profiles](https://github.com/moq-dev/moq/issues/12928) put CPU even with shared at 8 and 16 workers, and 6 to 9% higher at 32 with overlapping `chat` ranges, so record CPU and latency in the PR but don't gate on them.

Why flip now (superseding the earlier `#5688` saturation wait):

- [moq-dev/moq#11540](https://github.com/moq-dev/moq/pull/11540) moved UDP I/O on `MultiThread` (`workers = "shared"`) runtimes onto a dedicated OS thread for join-storm resilience, which adds a cross-thread wakeup per packet in normal operation (measured in `#11202` 2-hop relay probes: +10 µs p50, +39 µs p99, and ~4.5x more voluntary context switches vs single-threaded worker mode).
- Per-core `CurrentThread` workers (`workers = "auto"`, each owning its own `SO_REUSEPORT` UDP socket) give both join-storm isolation across cores and zero cross-thread packet handoff.

Steps:

1. **Pin `tokio-shared` explicitly and verify/fix the 2026-10-22 `tokio workers` skipped-groups note off-host**:
   - First update `bench/relay.sh:37-39` and `bench/relay.test.py:289` so the `tokio-shared` mode explicitly writes `workers = "shared"` instead of relying on the unset default (otherwise flipping the Linux default to `"auto"` turns the `"shared tokio"` baseline row into per-core workers).
   - In the 2026-10-22 runtime matrix (`f57c0aad`, 1 publisher × 256 subscribers at 60 fps of 1,200-byte one-frame groups on a 4-vCPU KVM host where the generator shared ~1.5 cores):

   | runtime | median relay cores | median RSS MB | lifetime p99 ms | skipped groups per round |
   | --- | --- | --- | --- | --- |
   | shared tokio | 1.315 | 176.4 | 15–17 | 0 / 0 / 0 |
   | 2 tokio workers | 1.249 | 171.8 | 18–32 | 12 / 48 / 0 |
   | 2 io_uring workers | 0.946 | 187.2 | 17–18 | 0 / 0 / 0 |

   - Re-run the `tokio-shared` vs `tokio-workers` comparison cleanly with the load generator isolated from the relay (on a separate host or pinned to disjoint CPU sets via `taskset` / extending `just bench-runtime` to pin relay and load generator separately) on current `main`, confirming whether those skips were host contention or a real tokio-worker stall/imbalance. Fix any real worker-mode stall before flipping the default; the flip requires worker mode to skip no more groups than `"shared"` at the same load. Report the latency/CPU/`vol_cs` comparison against `"shared"`, including 32 workers.
2. **Flip the Linux default in `rs/moq-relay/src/runtime.rs`**:
   - Default unset `runtime.workers` to `Workers::Auto` on Linux (staying `Workers::Shared` off Linux, or when a relay is stream-only or sets a QUIC-LB `lb_id` unless a count is set). Keep `Workers::Auto` sized from `available_parallelism`, capped at `kuic_sock::shard::MAX_SHARDS`, respecting cgroup quotas.
   - Keep `runtime.workers = "shared"` explicitly supported and `runtime.pin` off by default.
   - With the default flipped on Linux, `runtime.io_uring` no longer requires an explicit worker count.
3. **Update docs, bench scripts, and tests**:
   - Keep the explicit `workers = "shared"` wiring in `bench/relay.sh` and `bench/relay.test.py` so shared-vs-worker comparisons stay valid after the flip.
   - Update `doc/bin/relay/` and `rs/moq-relay/src/runtime.rs` help text for the new default.
   - Run `just ci` and relay integration tests covering both default (`auto`) and explicit `shared` modes.

Public API: `moq-relay` Linux default for unset `runtime.workers` changes from `"shared"` to `"auto"` (`"shared"` stays accepted as opt-out; no Rust library API break). Wire: none.

## Related

- [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202) - 2-hop relay latency measurement showing `#11540`'s cross-thread UDP wakeup cost in `"shared"` mode
- [Opt-in Linux AF_XDP QUIC UMEM backend and multi-buffer VAES](/quest/parked/quic-af-xdp.md) - future kernel-bypass work building on per-core workers
