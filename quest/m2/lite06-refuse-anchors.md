# [L] Simplify lite-05/06: drop timestamps, Rekey, FETCH, and anchor emulation

## Goal

In Rust (`rs/moq-net`) and JS (`js/net`), `moq-lite-05` and `moq-lite-06` drop non-load-bearing frame timestamps, `Rekey`, `FETCH` (client and server), and time/anchor emulation completely:

- A `lite-05/06` copy maps wire group sequence directly to and from an unscaled group key (`Timestamp::unscaled(sequence)`), treats the track as scale-less (`timescale: None`), ignores received wire frame timestamps on ingress, writes `0` (or group key) on egress where the old wire syntax requires a varint, and ages groups by arrival wall-clock for `max_age` / `max_delay`.
- `lite-05/06` `FETCH` is dropped on both client and server (refusing incoming `FETCH` on `lite-05/06` with `NOT_SUPPORTED`, deleting `FetchServeRun`, `FetchServe`, `#runFetch`, `lite/fetch.rs`, and `lite/fetch.ts`).
- Any subscription that starts or ends at a time (a `Time` start or end, or a time-bounded `Range`) over a `lite-05/06` copy fails with `NOT_SUPPORTED`, and all `lite-05/06` anchor/time emulation and `Rekey` plumbing are deleted.

Live subscriptions over `lite-05/06` copies (including released `hang` and `js/hang` clients, which decode media PTS from container payloads), the `lite-05/06` datagram bridge, everything over `lite-07`, and full `moq-transport` (IETF) interop (`ID_TIMESCALE` + `TIMESTAMP_TIE`, `FETCH`, filters, datagrams, `lite/ietf.rs`) keep working unchanged.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` on legacy lite support, expanded by `/quest-plan` on `moq-net` root causes):

- ✅ Drop `lite-05/06` frame timestamps completely, map wire sequence directly to/from unscaled group key, delete Rust `Rekey`, `Info::legacy` / `liveOnly`, `has_media_time`, and delete `quest/m3/js-rekey.md` (rejected: keep `Rekey` on `lite-05/06` and fix its edge cases). Audit of `moq-net-v0.3.24` (`3e69451e41`) confirmed `lite-05/06` wire timestamps were not load-bearing: `hang` and `js/hang` decode media PTS from container payloads, and untimed publishers stamped wall-clock `Timestamp::now()` or `Timestamp::ZERO`, so preserving or rekeying by them is wrong and broke `moq-hls` / `/fetch`.
- ✅ Drop all `lite-05/06` `FETCH` (client and server) as a planned compat break and delete `quest/m3/lite06-fetch-as-subscribe.md` (rejected: drop client-side `FETCH` only keeping server `FetchServe`; keep both). Audit of `moq-net-v0.3.24` confirmed no JS app called `fetchGroup()`, `lite-07` removes `FETCH`, and keeping `FETCH` costs ~650 LOC Rust + ~420 LOC JS.
- ✅ Refuse time-addressed subscriptions over `lite-05/06` copies and delete the emulation (rejected: keep emulating them). The `lite-06` wire cannot express them, no released client sends them, and their emulation has cost repeated fixes ([moq-dev/moq#9537](https://github.com/moq-dev/moq/pull/9537), [moq-dev/moq#8563](https://github.com/moq-dev/moq/pull/8563), [moq-dev/moq#9266](https://github.com/moq-dev/moq/pull/9266)).
- ✅ `m2`, before `0.22.0`, starting after [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) makes `lite-07` the default so `main`'s own sessions speak `lite-07` first and only released peers still speak `lite-05/06` (rejected: `m3`).
- ✅ Supersedes and closes [moq-dev/moq#9943](https://github.com/moq-dev/moq/pull/9943) (`fix/lite06-fetch-by-number`) and [moq-dev/moq#9783](https://github.com/moq-dev/moq/pull/9783) (`lite-06` sparse timestamp-key drops).

Caused by:
- [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848) - introduced `Rekey` on `lite-05/06` (peeking frame 0 timestamps and marking copies `Info::legacy` / `liveOnly`), which diverged from JS and broke `lite-05/06` addressing.

Deletions and changes in Rust (`rs/moq-net`) and JS (`js/net`):
1. **Drop `lite-05/06` timestamps & `Rekey`:**
   - Remove `Rekey`, `TrackEntry::arriving`, `Lead` frame-0 varint peeking, `Version::rekeys`, `Version::has_media_time`, `Info::legacy` / `liveOnly`, `unchecked` rewind bypasses, and B-frame clamping from `rs/moq-net/src/lite/subscriber.rs`, `rs/moq-net/src/model/track.rs`, `rs/moq-net/src/model/group.rs`, `rs/moq-net/src/lite/version.rs`, and their JS mirrors (`js/net/src/track.ts`, `js/net/src/lite/subscriber.ts`, `js/net/src/lite/version.ts`).
   - On `lite-05/06` ingress, ignore received frame timestamps and open groups as scale-less (`timescale: None`) at `Timestamp::unscaled(wire_sequence)`. On `lite-05/06` egress, map group keys to wire group sequence and write `0` (or key) for the legacy frame-timestamp delta varint.
2. **Drop `lite-05/06` `FETCH` (client and server):**
   - Delete `rs/moq-net/src/lite/fetch.rs`, `FetchServe` (`rs/moq-net/src/lite/publisher.rs`), `FetchServeRun` / `supports_fetch` (`rs/moq-net/src/lite/subscriber.rs`), `js/net/src/lite/fetch.ts`, server `FETCH` in `js/net/src/lite/publisher.ts`, and `#runFetch` in `js/net/src/lite/subscriber.ts`.
   - Refuse incoming `FETCH` streams (`0x3`) on `lite-05/06` with `NOT_SUPPORTED`, update `test/interop/compat/planned-breaks.json` and `test/interop/compat.sh` to remove `lite-05/06` `fetch` / `js-publish` fetch cells as a planned break, and record the migration note in PR `## Impact` for `MIGRATE.md`.
3. **Delete `lite-05/06` anchor and single-span emulation:**
   - Delete the `lite-05/06` branches of `Anchors::Refused`, `starts_at_keys` (keeping only what `moq-transport` needs), `edge_from_groups`, `fills_from_start`, `set_live_from` in `rs/moq-net/src/model/track.rs`, `Bounds::legacy` and `Frames::floor` in `rs/moq-net/src/lite/publisher.rs`, the `resolves_start` / `has_largest` / `resolves_anchors` / `has_ranges` branches that exist only for `lite-05/06` emulation, and their JS mirrors.
   - Keep `moq-transport` (IETF) full interop (`ietf/` `FETCH`, filters, `ID_TIMESCALE`, `TIMESTAMP_TIE`, datagrams) and keep the `lite-05/06` datagram bridge per [datagram-drop-sequence](/quest/m2/datagram-drop-sequence.md).

Validation:
- Report lines removed in Rust and JS.
- Check `/verify-subscribe` and `/verify-resume` if start resolution or resume changes.
- Run `just check`, `just test interop --all`, and `just test wire-compat` (verifying released `hang` / `js/hang` live playback over `lite-05/06` still works).

Public API: none removed; time-addressed subscriptions and `FETCH` over `lite-05/06` fail with `NOT_SUPPORTED`. Wire (planned break on legacy `lite-05/06` interop): `lite-05/06` `FETCH` is refused with `NOT_SUPPORTED` and `lite-05/06` frame timestamps are ignored/dropped (recorded in `MIGRATE.md` and `planned-breaks.json`).

## Required

- [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) - makes `lite-07` the default, so only released peers still speak `lite-05/06`
