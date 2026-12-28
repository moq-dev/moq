# [XS] Complete sans-IO moq-lite and moq-transport Rattle session state machines

## Goal

Graduate the base sans-IO `moq_track`, `moq_session`, and `moq_ietf_session` Rattle crates into `moq-dev/moq`, and complete the remaining unstarted sans-IO `moq-lite` followed-track proofs and `moq-transport` (IETF) session proofs and state machines directly in `moq-dev/moq`'s `rattle/` crates (`rattle/moq_session`, `rattle/moq_ietf_session`, `rattle/ietf_requests`, `rattle/ietf_tracks`, `rattle/session_wants`, `rattle/session_feed`, and new modular `<= ~1,000`-LOC `rattle/ietf_*` helper crates), all proven `#![never_panics]`, `#![total]`, and memory-bounded in 64-bit Rattle MIR with bidirectional `rs/moq-net` interop and `klaw` tests, without adding any public API for IETF-only features. Once all five child quests land, verify the combined proof, MIR-upload, interop, and trust-boundary documentation state, file the follow-up runtime cutover issue if not yet filed, and delete this epic to close [#14627](https://github.com/moq-dev/moq/issues/14627).

Non-goals:
- Re-porting features already landed on `kixel-ai/rattle2` `main` before `quest/m11/` retired: `ranges-asked-feed` in `rattle/moq_session`, and `SETUP`, `GOAWAY`, `REQUEST_UPDATE` base plumbing, and `PUBLISH_NAMESPACE` / `SUBSCRIBE_NAMESPACE` / `SUBSCRIBE_TRACKS` / `PUBLISH` ([kixel-ai/rattle2#536](https://github.com/kixel-ai/rattle2/pull/536)) in `rattle/moq_ietf_session`.
- Cutting `rs/moq-net` or `js/net` over to the graduated Rattle session cores here (deliberately deferred until these proofs/state machines land and `kixel-ai/rattle2`'s web backend spike [`quest/m14/mir2llvm-wasm32-spike.md`](https://github.com/kixel-ai/rattle2/blob/main/quest/m14/mir2llvm-wasm32-spike.md) plus measured relay/session perf and parity checks settle, matching the 2026-12-25 decision recorded in [origin-scope/session.md](/quest/0.23/origin-scope/session.md)).
- Adding any public `moq-net`, `@moq/net`, or `moq-ffi` API for IETF-only features (per `AGENTS.md`, `moq-lite` and `moq-net` outrank `moq-transport`; ignore IETF draft features that add cost without clear benefit).
- Porting `moq-lite` `FETCH` (replaced by bounded ranges in `lite-07`) or `moq-lite-08` session extensions landed in `0.23` ([lite-08-and-defaults.md](/quest/0.23/kixel-net/lite-08-and-defaults.md)); `lite-ranges-asked-proofs.md` targets the `moq-lite-07` session core graduated from `rattle2`, and `lite-08` coverage should be considered separately when `rattle/moq_session` adopts `lite-08`.

## Plan

Decided 2026-12-27 (maintainer, [#14627](https://github.com/moq-dev/moq/issues/14627)):
- ✅ Stop adding new shadow ports inside `kixel-ai/rattle2`, plan the remaining unstarted sans-IO session proofs and state machines directly in `quest/0.24/rattle-sansio-sessions/` gated on [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) ([#13783](https://github.com/moq-dev/moq/issues/13783)) and upstream `kixel-ai/rattle2` base-core (`moq_session` / `moq_ietf_session` / `moq_track`) graduation into `moq-dev/moq`, and split `moq-lite` `ranges-asked-proofs` from IETF `moq-transport` proofs/state machines so `moq-lite` is never blocked on IETF work (rejected: parking in `quest/parked/`; scoping only `moq-lite` and dropping IETF; deferring as an unquested issue until `#13783` lands).

Standing rules across all child quests:
- **Modular single-owner crates:** Keep new and modified sans-IO Rattle crates small (`<= ~1,000` LOC where practical), single-owner (`&mut self` + events), `#![never_panics]`, and `#![total]`, bounding every peer-controlled map, queue, and buffer by spent credit or an explicit documented limit well above real use.
- **IETF draft scope and discipline (`AGENTS.md`):** `rs/moq-net/src/version.rs` supports IETF drafts 23, 22, 20, and 18; `rattle/moq_ietf_session` targets `Version::Draft23` (newest draft) first, covering draft-20/22/23 wire mechanics (`PUBLISH_DONE`, tagless filtered `FETCH`, `SUBSCRIBE` head-fill live joins, request-carried `AUTHORIZATION TOKEN` renewal) and scoping draft-18-only mechanics (tagged joining `FETCH`, `GOAWAY` request-ID cutoff) explicitly as optional interop where needed. Port and prove only the internal sans-IO state machines needed to replace `rs/moq-net/src/ietf/` and `js/net/src/ietf/`, add no public API for IETF-only features, and skip IETF-only bells and whistles that add cost without clear benefit.
- **Trust boundary:** Rattle proves 64-bit MIR (`core`/`alloc`) only. `mir2rs`, any web/Wasm backend (`snek js`), `rustc`, `klaw` model checks, ASan/Miri, and bidirectional `moq-net` interop remain tested only. Every child updates its crate's proven-vs-tested documentation accordingly.
- **Proving and MIR uploads:** Run `snek prove --check` on Linux (`x86_64` or `aarch64`) with bwrap-free standalone `snek`, upload updated MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and verify `snek upload --check` and `just ci`.

Execution structure:
- **Base graduation prerequisite (one mechanical move, gated on `kixel-ai/rattle2` Wave 1):**
  0. [Graduate base moq_track, moq_session, and moq_ietf_session Rattle crates into moq](/quest/0.24/rattle-sansio-sessions/graduate-base-cores.md) (`[M]`)
- **Track A (`moq-lite`, runs in parallel and never blocked on IETF work):**
  1. [Prove bounded re-asks, no duplicate delivery, and no stranded readers for moq-lite followed tracks](/quest/0.24/rattle-sansio-sessions/lite-ranges-asked-proofs.md) (`[M]`)
- **Track B (`moq-transport` / IETF, independent of Track A):**
  1. [Prove IETF peer request ownership, bounds, and queue progress](/quest/0.24/rattle-sansio-sessions/ietf-request-table-and-progress-proofs.md) (`[M]`, supersedes [kixel-ai/rattle2#534](https://github.com/kixel-ai/rattle2/issues/534))
  2. [Port IETF moq-transport full SUBSCRIBE, TRACK_STATUS, late subgroups, and datagrams](/quest/0.24/rattle-sansio-sessions/ietf-subscribe-and-datagrams.md) (`[M]`, builds on encapsulated `PeerRequests`)
  3. [Port IETF moq-transport filtered FETCH, SUBSCRIBE head fills, and draft-18 joining FETCH](/quest/0.24/rattle-sansio-sessions/ietf-fetch.md) (`[M]`, builds on active IETF subscriptions)

### Closing task (this epic `README.md`, after all five children merge)

1. Run `snek prove --check`, `snek upload --check`, `just ci`, and bidirectional `rs/moq-net` interop tests across the graduated `rattle/moq_session` and `rattle/moq_ietf_session` suite on Linux (`x86_64` or `aarch64`).
2. Confirm proven-vs-tested trust-boundary docs for `rattle/moq_session` and `rattle/moq_ietf_session` distinguish 64-bit MIR proofs from tested translation/simulation/interop layers, and confirm no public API was added for IETF-only features (`just api-diff`).
3. File a follow-up GitHub issue tracking the measured cutover of `rs/moq-net` and `js/net` onto the graduated Rattle session cores (gated on web-backend and perf checks) if none exists yet, and delete this epic `README.md` to close [#14627](https://github.com/moq-dev/moq/issues/14627).

Public API: none. Wire: none.

## Required

- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - establishes the standalone `snek` toolchain, foundation crates (`kio`, `paths`, `kixel_net`), and native Rattle workflow in `moq-dev/moq` ([#13783](https://github.com/moq-dev/moq/issues/13783))

## Closes

- [#14627](https://github.com/moq-dev/moq/issues/14627)

## Related

- [Prepare standalone snek toolchain and Rattle foundation crates](/quest/0.23.x/moq-auth-rattle/README.md) - `0.22.x` bwrap-free `snek-v0.2.0` ARM64/x86-64 toolchain and foundation crate prerequisites ([#14480](https://github.com/moq-dev/moq/issues/14480))
- [Graduate moq_auth from rattle2 as native Rattle](https://github.com/moq-dev/moq/issues/13783) - Vertical Slice #2 proving the native Rattle workflow in `moq-dev/moq`
- [Unblock moq Rattle rewrites on azure-arm in parallel with kodecs once bwrap-free ARM64 snek-v0.2.0 ships](https://github.com/moq-dev/moq/issues/14480) - bwrap-free ARM64 `snek-v0.2.0` proving prerequisite
- [Prove peer request ownership, bounds and queue progress in the IETF session](https://github.com/kixel-ai/rattle2/issues/534) - retired upstream `rattle2` issue superseded by [ietf-request-table-and-progress-proofs.md](/quest/0.24/rattle-sansio-sessions/ietf-request-table-and-progress-proofs.md)

## Hosts

- linux - proving Rattle/AnTT contracts and checking MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
