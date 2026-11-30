# [M] Refuse time-addressed subscriptions and drop FETCH on lite-05/06

## Goal

In Rust (`rs/moq-net`) and JS (`js/net`), once `moq-lite-07` is the default, finish removing legacy `moq-lite-05` / `moq-lite-06` emulation that released clients do not need:

- `lite-05/06` `FETCH` is dropped on both client and server (refusing incoming `FETCH` on `lite-05/06` with `NOT_SUPPORTED`, deleting `FetchServeRun`, `FetchServe`, `#runFetch`, `lite/fetch.rs`, and `lite/fetch.ts`).
- Any subscription that starts or ends at a time (a `Time` start or end, or a time-bounded `Range`) over a `lite-05/06` copy fails with `NOT_SUPPORTED`, and all `lite-05/06` anchor/time/single-span emulation is deleted.

Live subscriptions over `lite-05/06` copies (whose timestamps and `Rekey` are already removed by drop-lite06-rekey-and-timestamps), the `lite-05/06` datagram bridge, everything over `lite-07`, and full `moq-transport` (IETF) interop (`ID_TIMESCALE` + `TIMESTAMP_TIE`, `FETCH`, filters, datagrams, `lite/ietf.rs`) keep working unchanged.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` on legacy lite support and `/quest-plan` on `moq-net` root causes):

- ✅ Drop all `lite-05/06` `FETCH` (client and server) as a planned compat break and delete `quest/m3/lite06-fetch-as-subscribe.md` (rejected: drop client-side `FETCH` only keeping server `FetchServe`; keep both). Audit of `moq-net-v0.3.24` (`3e69451e41`) confirmed no JS app called `fetchGroup()`, `lite-07` removes `FETCH`, and keeping `FETCH` costs ~650 LOC Rust + ~420 LOC JS.
- ✅ Refuse time-addressed subscriptions over `lite-05/06` copies and delete the emulation (rejected: keep emulating them). The `lite-06` wire cannot express them, no released client sends them, and their emulation has cost repeated fixes ([moq-dev/moq#9537](https://github.com/moq-dev/moq/pull/9537), [moq-dev/moq#8563](https://github.com/moq-dev/moq/pull/8563), [moq-dev/moq#9266](https://github.com/moq-dev/moq/pull/9266)).
- ✅ `m2`, before `0.22.0`, starting after [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) makes `lite-07` the default so `main`'s own sessions speak `lite-07` first and only released peers still speak `lite-05/06` (rejected: `m3`). Dropping `lite-05/06` timestamps and `Rekey` was split into drop-lite06-rekey-and-timestamps so the Smoke Nightly `interop-runner` failure can be fixed immediately without waiting for `lite07-finalize`.
- ✅ Supersedes and closes [moq-dev/moq#9783](https://github.com/moq-dev/moq/pull/9783) (`lite-06` sparse timestamp-key drops).

Decided 2026-11-30 (maintainer, /quest-run, on [#9965](https://github.com/moq-dev/moq/pull/9965)):

- ✅ Keep the `lite-05/06` datagram bridge as it stands when a stream group and a different datagram on separate same-name tracks share a key through a `lite-05/06` hop and a moq-transport relay emits both as object `(key, 0)`: it needs equal timestamps on same-named tracks over a legacy hop, and the fix would redesign the bridge (rejected: serving the stream alone at the first legacy bridge; an m3 follow-up quest).
- ✅ Send a `lite-05/06` datagram key above 2^53-1, or whose exclusive end is exactly 2^53, as it is, though a released JS reader rejects it (rejected: capping `lite-05/06` datagram keys at 2^53-1, which would also drop them for released Rust readers, which take 62-bit sequences).

Deletions and changes in Rust (`rs/moq-net`) and JS (`js/net`):
1. **Drop `lite-05/06` `FETCH` (client and server):**
   - Delete `rs/moq-net/src/lite/fetch.rs`, `FetchServe` (`rs/moq-net/src/lite/publisher.rs`), `FetchServeRun` / `supports_fetch` (`rs/moq-net/src/lite/subscriber.rs`), `js/net/src/lite/fetch.ts`, server `FETCH` in `js/net/src/lite/publisher.ts`, and `#runFetch` in `js/net/src/lite/subscriber.ts`.
   - Refuse incoming `FETCH` streams (`0x3`) on `lite-05/06` with `NOT_SUPPORTED`, keep the `lite-05/06` fetch cells in `test/interop/compat.sh` so `--remeasure` still tracks them, pin only the measured failures as a planned break in `test/interop/compat/planned-breaks.json`, and record the migration note in PR `## Impact` for `MIGRATE.md`.
2. **Delete `lite-05/06` anchor and single-span emulation:**
   - Delete the `lite-05/06` branches of `Anchors::Refused`, `starts_at_keys` (keeping only what `moq-transport` needs), `edge_from_groups`, `fills_from_start`, `set_live_from` in `rs/moq-net/src/model/track.rs`, `Bounds::legacy` and `Frames::floor` in `rs/moq-net/src/lite/publisher.rs`, the `resolves_start` / `has_largest` / `resolves_anchors` / `has_ranges` branches that exist only for `lite-05/06` emulation, and their JS mirrors.
   - Keep `moq-transport` (IETF) full interop (`ietf/` `FETCH`, filters, `ID_TIMESCALE`, `TIMESTAMP_TIE`, datagrams) and keep the `lite-05/06` datagram bridge per datagram-drop-sequence ([#9965](https://github.com/moq-dev/moq/pull/9965)).

Validation:
- Report lines removed in Rust and JS.
- Check `/verify-subscribe` and `/verify-resume` if start resolution or resume changes.
- Run `just check`, `just test interop --all`, and `just test wire-compat` (verifying released `hang` / `js/hang` live playback over `lite-05/06` still works).
- Re-verify Nightly's bursty audio rows, as the maintainer asked on closing [moq-dev/moq#9783](https://github.com/moq-dev/moq/pull/9783), with `Join::DEFAULT` (`rs/moq-mux/src/container/join.rs`) lowered to 20 ms on a dispatched branch run, since the shipped 100 ms groups hide a history-wide drop rescan: once unforced, confirming publishers and players negotiate `lite-07`, and once with the players forced to `lite-06`, so the relay serves the `lite-07` publishers' sparse group keys as `lite-06` wire IDs. In each, the relay sends SUBSCRIBE_DROPs after a budget widening only for the groups it newly covers (count them with a temporary counter), and the opus rows' target p95 and trimmed ms/min stay at `main`'s level.

Public API: none removed; time-addressed subscriptions and `FETCH` over `lite-05/06` fail with `NOT_SUPPORTED`. Wire (planned break on legacy `lite-05/06` interop): `lite-05/06` `FETCH` is refused with `NOT_SUPPORTED` (recorded in `MIGRATE.md` and `planned-breaks.json`).

## Required

- [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) - makes `lite-07` the default, so only released peers still speak `lite-05/06`
- [Export HLS from lite-05/06 copies as untimed tracks](/quest/m2/hls-export-untimed.md) - keeps HLS export and recording of lite-05/06 publishers working once their time-addressed reads are refused
