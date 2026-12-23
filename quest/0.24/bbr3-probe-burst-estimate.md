# [M] Reject token-bucket burst inflation in BBR3 bandwidth estimates

## Goal

After media goes light, probing through a token bucket with a burst allowance never reports a send-rate estimate the link cannot sustain, while probing still discovers genuine extra capacity (preserving the sparse-downshift probe recovery from [#12649](https://github.com/moq-dev/moq/pull/12649)).

## Plan

Imported 2026-12-22 from [#13085](https://github.com/moq-dev/moq/issues/13085). No single PR caused this: `update_max_bw` has admitted application-limited samples above `max_bw` since BBR3 was added (with `aged_bw_filter` added in [#9460](https://github.com/moq-dev/moq/pull/9460) and app-limited `raise_bw_delay` in [#12649](https://github.com/moq-dev/moq/pull/12649)).

Decided 2026-12-22 (maintainer, 0.22 release audit after closing [moq-dev/moq#13187](https://github.com/moq-dev/moq/pull/13187)): ✅ reject `#13187`'s 3 AFK wire/CC changes (exceeding the peer's `moq-lite` `PROBE` target, injecting new padded PING traffic on the wire, still overshooting up to 202% behind 16 KiB buckets, and doubling `cc-sim` runtime). Any future fix must stay within the peer's `PROBE` target, add no padded PING wire traffic, and keep `cc-sim` fast.

Root cause and catch:
- KBR (MoQ's default congestion controller, `rs/moq-tokio/src/quic.rs:282`) runs `kongest::bbr3`. When media drops below the bottleneck rate (for example 64 kbps on a 200 kbps token-bucket shaper), the bucket refills. A probe's initial burst passes at line rate, producing a rate sample near `burst / RTT` (`rs/kongest/src/rate.rs:212-238`).
- `Bbr3::update_max_bw` (`rs/kongest/src/bbr3/mod.rs:881`) accepts any application-limited sample at or above `max_bw` with no sustained-delivery check. Lines `885-886` (`delivered > self.smss`) gate only `aged_bw_filter` aging, while lines `892-896` still raise `aged_bw_filter`, and `Bbr3::raise_bw_delay` (`rs/kongest/src/bbr3/mod.rs:2092`) also raises `bw_delay` on any probing sample above `bw_delay`. `Bbr3::metrics` (`rs/kongest/src/bbr3/mod.rs:2523-2536`) reports `min(max_bw, aged_bw(), bw_shortterm, bw_delay)`, so the estimate jumps to 1 to 23 Mbps and holds there for ~20 s.
- Filtering only `delivered <= smss` is insufficient: [#13085](https://github.com/moq-dev/moq/issues/13085)'s repro table shows 16 KiB burst rows (~12 to 13 MSS) inflating to 1 to 3.3 Mbps alongside the 1500 B rows.

Steps:
- Reproduce the inflation with a deterministic `kongest` BBR3 unit test (driving token-bucket burst flights of both 1500 B and 16 KiB after a light phase) and with [#13085](https://github.com/moq-dev/moq/issues/13085)'s `moq-shaper` real-socket scenario across the 1 B, 1500 B, and 16 KiB burst rows (0 ms, 10 ms, and 40 ms delay).
- Require sustained delivery across the burst window in `rs/kongest/src/bbr3/mod.rs` (covering `update_max_bw`, `aged_bw_filter`, and `raise_bw_delay`) before a probing or application-limited sample raises the reported estimate (and check whether `BandwidthProbe::judge` in `rs/kuic/src/connection/bandwidth_probe.rs` needs its round accounting kept aligned so a probe still runs long enough to verify genuine extra capacity after a burst drains).
- Keep [#12649](https://github.com/moq-dev/moq/pull/12649)'s probe recovery intact: verify both the merge-gate tests in `rs/kuic/src/tests/probe.rs` and the release-mode nightly acceptance suite (`just rs quic-sim`, including the `Watch` and `Ladder` recovery rows) still recover the target within their existing budgets. Run the standalone congestion benchmark (`just bench-cc`, excluded from CI) if `bench/cc-sim` is affected.
- Keep recovery from a healed link collapse ([#13140](https://github.com/moq-dev/moq/issues/13140)): two packets sharing a round trip must still raise `bw_delay`, as `probe_up_recovers_from_a_healed_collapse` in `rs/kongest/src/bbr3/mod.rs` checks.
- Add deterministic regression tests (unit tests in `rs/kongest/src/bbr3/` and/or simulated token-bucket link coverage in `rs/kuic/src/tests/probe.rs`) covering both single-packet (1500 B) and multi-packet (16 KiB) bursts under light-media probing plus genuine capacity widening; avoid slow host-clock waits in unit tests.
- Run `nix develop --command just bench-kuic count` against the merge-base per `rs/kuic/AGENTS.md` (since `kuic` runs `kongest` per packet) and explain any instruction-count changes in `## Validation`; keep `rs/kongest/src/bbr3/proofs.rs` Kani proofs passing.

Public API: none. Wire: none.

## Closes

- [#13085](https://github.com/moq-dev/moq/issues/13085)

## Related

- [Probe up to a target bitrate](/quest/parked/probe/README.md) - session probing architecture and target-recovery contract
