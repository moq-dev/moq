# [M] Prove bounded re-asks, no duplicate delivery, and no stranded readers for moq-lite followed tracks

## Goal

Prove in 64-bit Rattle MIR the two followed-track subscription properties deferred from `ranges-asked-feed` (per the maintainer decision on [kixel-ai/rattle2#269](https://github.com/kixel-ai/rattle2/pull/269)) directly in `moq-dev/moq`'s graduated `rattle/session_wants`, `rattle/session_feed`, `rattle/track_engine`, and `rattle/moq_session` crates:
1. No group is asked for twice by one subscription except within a range whose ends are missing, and no group is delivered to a reader twice.
2. No reader waiting for a group is stranded once no subscription owes that group or the track ends.

Non-goals: re-implementing `ranges-asked-feed` (already landed on `kixel-ai/rattle2` `main` before `quest/m11/` retired), changing manual `subscribe` overlapping-subscription semantics, porting `moq-lite` `FETCH` (replaced by bounded ranges in `lite-07`), extending `rattle/moq_session` to `moq-lite-08` (these proofs target the `moq-lite-07` session core graduated from `rattle2`; reconsider `lite-08` coverage separately when `rattle/moq_session` adopts `lite-08`), or waiting on any IETF `moq-transport` quest.

## Plan

This quest runs in parallel with and completely independently of the IETF `moq-transport` track in this epic so `moq-lite` verification is never blocked on IETF work.

- **No redundant re-asks or duplicate delivery:**
  - Keep the settled `never split` trimming and gap-joining design of `rattle/session_wants` (`src/asked.rt`, `src/fit.rt`, `src/range.rt`) and the followed-track API (`Endpoint::{follow, unfollow, ask, track_info}`, `Wish`, `Since`, `Event::Over`) while keeping manual `subscribe` supporting overlapping subscriptions on the same track.
  - Extend AnTT contracts across `rattle/session_wants` and `rattle/session_feed` (`src/feed.rt`, `src/feeds.rt`, `src/heard.rt`, `src/miss.rt`) beyond single-range `Trims` to prove that across range handovers and updates within one subscription, each newly requested range starts and ends with an unaccounted-for group (so no already-accounted group is asked for again except inside a range whose ends are missing), and no group is delivered to a reader twice.
- **No stranded waiting readers:**
  - Tie `rattle/track_engine`'s linear `Owed` invariant to the state of every waiting reader across `rattle/session_feed` and `rattle/moq_session`, proving that every reader waiting for a group is settled once no subscription owes it or the track ends.
  - Preserve `#![never_panics]`, `#![total]`, and all existing peer-memory and cache-boundary invariants (never inventing content, skips, or ends; resolving boundaries only at proven `GROUP_END` spans, `SUBSCRIBE_SKIP`, or upstream `SUBSCRIBE_START`).
- **Cross-check, docs, and MIR upload:**
  - Cross-check with bounded Rattle interpreter cases, translated Rust endpoint tests (debug, release, ASan, Miri), two-endpoint `klaw` schedules (including range handovers, missing ends, stream/buffer exhaustion, and overlapping manual subscriptions), and bidirectional interop with `rs/moq-net`'s `moq-lite` driver.
  - Update the proven-vs-tested documentation for `rattle/moq_session`, `rattle/session_wants`, and `rattle/session_feed` to move both properties from tested to **Proven** (about 64-bit Rattle MIR only), while keeping `mir2rs`, `klaw`, ASan/Miri, and `moq-net` wire interop explicitly **Tested**.
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload updated MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and confirm `snek upload --check` and `just ci` pass.

Public API: none. Wire: none.

## Required

- [Graduate base moq_track, moq_session, and moq_ietf_session Rattle crates into moq](/quest/0.24/rattle-sansio-sessions/graduate-base-cores.md) - moves `rattle/moq_session`, `rattle/session_wants`, `rattle/session_feed`, and `rattle/track_engine` into `moq-dev/moq`

## Related

- [Port remaining sans-IO moq-lite and moq-transport (IETF) session state machines directly in moq-dev/moq](https://github.com/moq-dev/moq/issues/14627) - parent tracking issue (closed by this epic's `README.md`)
- [Complete sans-IO moq-lite and moq-transport Rattle session state machines](/quest/0.24/rattle-sansio-sessions/README.md) - parent epic holding the `moq-auth-rattle` gate
- [Prove IETF peer request ownership, bounds, and queue progress](/quest/0.24/rattle-sansio-sessions/ietf-request-table-and-progress-proofs.md) - parallel IETF session proof quest (no dependency in either direction)

## Hosts

- linux - proving Rattle/AnTT contracts and uploading MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
