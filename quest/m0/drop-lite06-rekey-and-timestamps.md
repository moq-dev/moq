# [M] Drop lite-05/06 timestamps and delete Rekey to preserve wire Group IDs

## Goal

In Rust (`rs/moq-net`) and JS (`js/net`), `moq-lite-05` and `moq-lite-06` drop non-load-bearing frame timestamps and `Rekey`: a `lite-05/06` copy maps wire group sequence directly to and from an unscaled group key (`Timestamp::unscaled(sequence)`), treats the track as scale-less (`timescale: None`), ignores received wire frame timestamps on ingress, writes `0` (or group key) on egress where the old wire syntax requires a varint, and ages groups by arrival wall-clock for `max_age` / `max_delay`.

This fixes the Smoke Nightly `interop-runner` regression (`data-subgroup-basic` and `moq-test-*`, `moq-dev-rs_to_moq-dev-rs_docker.log`), where a client publishing groups `0, 1, 2` received Group IDs like `218136418141, 218136418157, 218136418172` (wall-clock `Timestamp::now()` ms since MoQ's 2020-01-01 `EPOCH`) because `lite/subscriber.rs`'s `Rekey` rekeyed wire sequences onto frame 0's wall-clock timestamp.

Non-goals: dropping `lite-05/06` `FETCH` or refusing time-addressed `lite-05/06` subscriptions (handled in [lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md) after `lite-07` becomes default); changing `moq-transport` (IETF) Group ID handling (verified: `ietf/subscriber.rs:6485` and `ietf/publisher.rs:7137` already pass `group_id` directly with no wall-clock synthesis).

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` on `moq-net` root causes and Smoke Nightly `interop-runner` failure):

- ✅ Drop `lite-05/06` frame timestamps completely, map wire sequence directly to/from unscaled group key (`Timestamp::unscaled(sequence)`), delete Rust `Rekey`, `Info::legacy` / `liveOnly`, `has_media_time`, and delete `quest/m3/js-rekey.md` (rejected: keep `Rekey` on `lite-05/06` and fix its edge cases; keep a separate wire-sequence-to-key map as in [moq-dev/moq#9943](https://github.com/moq-dev/moq/pull/9943)).
- ✅ Split into `m0` (unblocked, not waiting on [lite07-finalize](/quest/m2/lite07-finalize.md)) so the broken Smoke Nightly `interop-runner` job turns green immediately without waiting for `lite-07` to become default.
- ✅ Supersedes and closes [moq-dev/moq#9943](https://github.com/moq-dev/moq/pull/9943) (`fix/lite06-fetch-by-number`).

Caused by:
- [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848) - introduced `Rekey` on `lite-05/06` (`rs/moq-net/src/lite/subscriber.rs:256-511, 2022-2067`), which peeked frame 0's zigzag timestamp (`Timestamp::now()` on untimed publishers = ~218e9 ms since `EPOCH` `2020-01-01T00:00:00Z`) and rekeyed wire groups `0, 1, 2` to wall-clock keys that `moq-relay` then forwarded verbatim as wire Group IDs (found by Nightly Smoke `interop-runner`, passed at `fd60441e64` before `#9848`).

Why `lite-05/06` timestamps are dropped (and why preserving them independently of group IDs is incompatible with removing `Rekey`):
- Under [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848), `moq-net` requires `frame_0.timestamp.value() == group.start` on every timed track (`lite-07` omits frame 0's timestamp delta on the wire, and IETF `draft-23` rejects any first object whose timestamp differs from `Group ID` with `TimestampMismatch` at `rs/moq-net/src/ietf/subscriber.rs:8498-8504`). Preserving arbitrary `lite-05/06` frame timestamps while keying groups by wire sequence `0, 1, 2` violates that invariant; keeping them requires `Rekey`, which the maintainer explicitly rejected.
- Audit of `moq-net-v0.3.24` (`3e69451e41`) confirmed media playback is unaffected: both Rust `hang` and `js/hang` decode media PTS from the container payload (`legacy` VarInt prefix or CMAF `tfdt`), no released `lite-05/06` publisher emits `raw`/`cts` (first-party publishers stay on `legacy` until `lite-08`, per [lite07-finalize](/quest/m2/lite07-finalize.md)), and untimed publishers automatically stamped wall-clock `Timestamp::now()` or `Timestamp::ZERO`.
- Planned compatibility break (explicitly accepted by the maintainer on 2026-11-29): released raw-track `moq-ffi` / `py/moq-rs` bindings (`rs/moq-ffi/src/producer.rs:847`, `consumer.rs:16`) speaking `lite-05/06` will no longer preserve wire `timestamp_us` across upgraded relays; document this in PR `## Impact` for `MIGRATE.md`.
- Removing `Rekey` restores `group key == wire sequence` on `lite-05/06` immediately (aligning Rust with JS, which never implemented `Rekey`) and unbreaks `lite-05/06` relay forwarding until [lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md) drops `lite-05/06` `FETCH` and anchor emulation after `lite07-finalize`.

Changes in Rust (`rs/moq-net`) and JS (`js/net`):
1. Delete `Rekey`, `TrackEntry::arriving`, `Lead` frame-0 varint peeking, `Version::rekeys`, `Version::has_media_time`, `Info::legacy` / `liveOnly`, `unchecked` rewind bypasses, and B-frame clamping from `rs/moq-net/src/lite/subscriber.rs`, `rs/moq-net/src/model/track.rs`, `rs/moq-net/src/model/group.rs`, `rs/moq-net/src/lite/version.rs`, and their JS mirrors (`js/net/src/track.ts`, `js/net/src/lite/subscriber.ts`, `js/net/src/lite/version.ts`).
2. On `lite-05/06` ingress, ignore received frame timestamps and open groups as scale-less (`timescale: None`) at `Timestamp::unscaled(wire_sequence)`. On `lite-05/06` egress, write the group key directly as wire group sequence and write `0` (or group key) for the legacy frame-timestamp delta varint.
3. Keep `moq-transport` (IETF) Group ID and `ID_TIMESCALE` / `TIMESTAMP_TIE` handling unchanged, and keep the `lite-05/06` datagram bridge intact.

Validation:
- Regression test: a `lite-05/06` publisher sending groups `0, 1, 2` stamped with `Timestamp::now()` through `moq-relay` to a `lite-06` and an IETF draft-18/22 subscriber delivers wire Group IDs `0, 1, 2` verbatim (never wall-clock timestamps).
- Verify the Smoke `interop-runner` `moq-dev-rs` pair (`data-subgroup-basic` and `moq-test-*`) passes again, plus `just check`, `just test interop --all`, and `just test wire-compat`.
- Report lines removed in Rust and JS.

Public API: none. Wire (planned legacy `lite-05/06` simplification): `lite-05/06` frame timestamps are ignored on ingress and zeroed/keyed on egress; wire group IDs `0, 1, 2` pass through untouched.

## Related

- [Refuse time-addressed subscriptions and drop FETCH on lite-05/06](/quest/m2/lite06-refuse-anchors.md) - finishes `lite-05/06` cleanup after `lite-07` becomes the default
- [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) - makes `lite-07` the default
