# [M] Recover KBR bandwidth promptly after a link collapse heals

## Goal

After a collapsed link heals, a KBR sender in `ProbeBW::Up` raises `bw_delay` and its pacing rate within a few probe waits instead of staying pinned near the collapsed rate at a pacing gain of `1.0` and one packet per round trip, so live media resumes timely delivery.

Non-goals: changing idle-restart behavior in `ProbeBW::Cruise`, `ProbeBW::Down`, or `ProbeBW::Refill`; adding new public API or wire changes.

## Plan

Imported 2026-12-22 from [#13140](https://github.com/moq-dev/moq/issues/13140).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13140](https://github.com/moq-dev/moq/issues/13140)): ✅ keep `ProbeBW::Up`'s pacing gain on idle restart while `bw_delay` bounds `bw`, trace `probe_inflight`, `probe_rtt_congested`, and `rs/kuic/src/connection/bandwidth_probe.rs` and fix if a separate cause blocks filling, and cross-link with [#13100](https://github.com/moq-dev/moq/pull/13100)'s `bbr3-probe-burst-estimate.md` so each runs the other's regression test (rejected: closing [#13140](https://github.com/moq-dev/moq/issues/13140)).

Verified root cause on `origin/main`:

- `Bbr3::handle_restart_from_idle` (`rs/kongest/src/bbr3/mod.rs:1545-1564`) calls `self.set_pacing_rate_with_gain(1.0)` for every `BbrState::ProbeBw(_)` whenever `self.inflight == 0 && app_limited`.
- Once KBR's RTT step-down lowers `bw_delay` to a collapsed link's rate (for example 64 kbit/s), pacing releases a single packet per round trip. Each send sees `sent.in_flight <= u64::from(sent.bytes)` in `Delivery::on_sent` (`rs/kongest/src/rate.rs:88-103`), resets `first_send_time` and `delivered_time`, and stays marked `is_app_limited` while `app_limited != 0`. Every send therefore enters `handle_restart_from_idle`, clamping `ProbeBW::Up`'s pacing gain from `1.25` back down to `1.0` (~`0.99 * bw`).
- `Bbr3::raise_bw_delay` (`rs/kongest/src/bbr3/mod.rs:2082-2096`) raises `bw_delay` only on a delivery sample strictly above `self.bw_delay`, and application-limited samples never end `ProbeBW::Up`. The sender stays stuck at ~1 packet per RTT until a second packet happens to sit in flight at once.
- `Bbr3::maybe_fill_probe_bw_up` (`rs/kongest/src/bbr3/mod.rs:1185-1192`) sets `bw_probe_fill = true`, yet the repro in [#13140](https://github.com/moq-dev/moq/issues/13140) (`MOQ_FAULT_SEED=2 MOQ_FAULT_CASE=1254 MOQ_FAULT_CASES=1 just test fault-schedules` on [#12829](https://github.com/moq-dev/moq/pull/12829)) still stayed at one packet per round. Trace `Bbr3::probe_inflight` (`rs/kongest/src/bbr3/mod.rs:2009-2039`, which returns `None` while `self.probe_rtt_congested.is_some()`, set at line 1816 and cleared in `set_min_rtt_stamp` at line 1417) and `Conn::bandwidth_probe_ready` (`rs/kuic/src/connection/bandwidth_probe.rs:265-324`, including `target == 0`, `in_flight.bytes + untracked >= inflight`, and `find_bandwidth_probe_source`) to determine whether a separate cause prevented a due fill from sending.

Implementation steps:

1. In `rs/kongest/src/bbr3/mod.rs` (`handle_restart_from_idle`), keep `ProbeBW::Up`'s pacing gain on idle restart while `bw_delay` bounds `bw`, leaving `ProbeBW::Cruise`, `ProbeBW::Down`, and `ProbeBW::Refill` idle-restart behavior untouched.
2. Trace `probe_inflight`, `probe_rtt_congested`, and `rs/kuic/src/connection/bandwidth_probe.rs` on the collapse-and-heal repro. If a separate bug prevents a due fill from sending when the pacer allows only one packet per round, fix that cause too; otherwise document why filling did not run (for example if the relay peer connection has no probe target set or `probe_rtt_congested` suppressed it intentionally).
3. Coordinate with [#13100](https://github.com/moq-dev/moq/pull/13100) (`quest/0.22.0/bbr3-probe-burst-estimate.md`, not yet on `main`): sustained-delivery gating before application-limited samples raise `bw_delay` must not block this post-collapse heal recovery. If that quest has landed before this PR, run its token-bucket burst-inflation regression tests together with this fix; otherwise ensure the change remains compatible with sustained-delivery validation.
4. If [#12829](https://github.com/moq-dev/moq/pull/12829) has already landed on `main`, remove the `"a healed link carries the media again"` / `#13140` entry from `KNOWN` in `rs/moq-relay/tests/integration/fault_schedules.rs` and verify the repro case passes.

Verification:

- Add a standalone deterministic unit test (in `rs/kongest/src/bbr3/` and/or `rs/kuic/src/tests/probe.rs`) stepping a link down to 64 kbit/s and back up with bursty media, verifying it fails before the fix and recovers within a few probe waits after the fix.
- Run the burst-inflation regression tests from [#13100](https://github.com/moq-dev/moq/pull/13100) if already landed.
- Run `rs/kuic/src/tests/probe.rs` (both merge-gate tests and the nightly release-mode acceptance suite via `just rs quic-sim`).
- Keep the Kani proofs in `rs/kongest/src/bbr3/proofs.rs` passing.
- Run `nix develop --command just bench-kuic count` against the merge-base per `rs/kuic/AGENTS.md` (since `kuic` runs `kongest` per packet) and paste the table and explanation of any count changes in PR `## Validation`.

Public API: none. Wire: none.

## Closes

- [#13140](https://github.com/moq-dev/moq/issues/13140)

## Related

- [moq-dev/moq#13100](https://github.com/moq-dev/moq/pull/13100) - plans `quest/0.22.0/bbr3-probe-burst-estimate.md` (not yet on `main`); sustained delivery before application-limited samples raise `bw_delay` interacts with this heal recovery, so both quests must run each other's regression tests
- [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) - adds `rs/moq-relay/tests/integration/fault_schedules.rs` with the `KNOWN` entry for `#13140` (delete that entry if `#12829` lands first)
