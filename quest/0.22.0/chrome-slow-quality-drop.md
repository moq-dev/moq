# [M] Drop Chrome's relay bandwidth estimate promptly under congestion

## Goal

The relay's bandwidth estimate for a Chrome viewer falls promptly after the link slows, so the player steps down before video freezes for seconds.

Non-goals: inventing a hard downgrade latency target (none is set; [audio-bufferbloat-av](/quest/0.22.0/audio-bufferbloat-av.md) budgets the measured times from scheduled runs and leaves lowering them to this fix), tuning `js/watch` (the player already selects the lower rung in the same 250 ms sample once the estimate drops), changing native-recovery behavior ([moq-dev/moq#12726](https://github.com/moq-dev/moq/pull/12726) already brought it to a 4.875 s mean inside its unchanged 5.0 s guard), or up-switch probing ([moq-dev/moq#4773](https://github.com/moq-dev/moq/issues/4773) and [probe](/quest/parked/probe/README.md)).

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [#12797](https://github.com/moq-dev/moq/issues/12797)):

- ✅ Fix the relay's bandwidth estimate for Chrome viewers (rejected: fixing only the test report; closing).
- ✅ The `test/audio-quality` A/V report bug, which hid the switch, downgrade, and upgrade numbers, is fixed on its own in [#12820](https://github.com/moq-dev/moq/issues/12820) (rejected: fixing it here, which would hold [audio-bufferbloat-av](/quest/0.22.0/audio-bufferbloat-av.md)'s scheduled runs behind a cause nobody has found yet).
- ✅ Drop the issue's native-recovery half: [moq-dev/moq#12726](https://github.com/moq-dev/moq/pull/12726) brought native recovery to a 4.875 s mean, inside its unchanged 5.0 s guard.

### Measured baseline (2026-12-21, after PR #12726)

From one desktop run of `just test audio-quality --av --profiles av-bloat --codecs opus --duration 85` (link falls from 4 Mbit/s to 450 kbit/s at 30.0 s behind a 1 s queue; times from shaper start in 250 ms samples):

- 30.1 s: estimate 4081 kbit/s, RTT 32 ms, 480p.
- 31.6 s: estimate 4061 kbit/s, RTT 465 ms.
- 33.6 s: still 4061 kbit/s and 465 ms.
- 33.8 s: estimate 1949 kbit/s, RTT 548 ms, still 480p.
- 34.3 s: estimate 381 kbit/s, and the player selects 240p in the same sample.
- 34.8 s: first 240p frames painted.
- Whole run: 19.5 freezes/min, longest freeze 609 ms, ~0.4 s of audio trimmed. The link rate returns at 45 s and the top rung is selected again around 49.1 s.

### Root-cause and fix the relay's Chrome bandwidth estimate

The cause is not yet established; diagnose it before changing code, and do not assume a player-side delay (`js/watch` is not the bottleneck).

Starting observations:

- `just bench-cc` already shows a prompt drain in simulation (1.81 s); explain why a live Chrome WebTransport viewer differs.
- Chrome supplies no QUIC receive timestamps.
- `ProbeServe` (`rs/moq-net/src/lite/publisher.rs:822-862,981-988`) reports a bitrate move of `>= 25%` (`PROBE_MAX_DELTA`) immediately via `bitrate_due`, while an RTT change under `25%` (`PROBE_RTT_DELTA`) waits, which explains the flat 465 ms RTT reading while the bitrate estimate held at 4061 kbit/s, but does not yet explain why the relay's underlying estimate held for ~3.5-4 s.

Steps:

- Trace the relay's congestion-control / bandwidth-estimate samples alongside Chrome's ACKs during `av-bloat` (and compare against `just bench-cc`) to identify why the estimate stays near 4 Mbit/s until ~33.8 s.
- Fix the root cause in the relay/transport estimator path without breaking `just bench-cc` guards or adding arbitrary thresholds.
- Add deterministic simulation or unit regression coverage reproducing the Chrome-like ACK/feedback pattern that kept the estimate high, and record before/after `av-bloat` metrics in PR `## Validation`. If [#12820](https://github.com/moq-dev/moq/issues/12820) is still open, read the switch times from the row's samples, since the report prints `0` switches and `n/a`.

Public API: none. Wire: none.

## Closes

- [#12797](https://github.com/moq-dev/moq/issues/12797)

## Related

- [Enforce the A/V bufferbloat budgets and the native pulse rows](/quest/0.22.0/audio-bufferbloat-av.md) - budgets the measured downgrade and upgrade times from scheduled runs and leaves lowering them to this fix
- [Probe up to a target bitrate](/quest/parked/probe/README.md) - up-switch probing ([#4773](https://github.com/moq-dev/moq/issues/4773)), orthogonal to downgrading under congestion
