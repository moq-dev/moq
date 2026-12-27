# [M] Port IETF moq-transport filtered FETCH, SUBSCRIBE head fills, and draft-18 joining FETCH

## Goal

Port `moq-transport`'s `FETCH` and live-group head-fill state machines into modular single-owner sans-IO Rattle crates (`<= ~1,000` LOC each, e.g. `rattle/ietf_fetch`) wired into `rattle/moq_ietf_session`:
1. Draft-20/22/23 tagless filtered `FETCH` (`FetchType::Filtered`) and `SUBSCRIBE` head-fill stitching (fetching objects `0..=k` of `SUBSCRIBE_OK`'s `Largest` group and handing the group producer cleanly to the live tail starting at `k + 1`, matching `rs/moq-net/src/ietf/fetch.rs`, `rs/moq-net/src/ietf/publisher/subscribe.rs`, `rs/moq-net/src/ietf/publisher/advertise.rs`, `rs/moq-net/src/ietf/subscriber/plan.rs`, `rs/moq-net/src/ietf/subscriber/ingest.rs`, and `js/net/src/ietf/{fetch,fetch_serve,join}.ts`).
2. Draft-18 tagged `Standalone`, `RelativeJoining`, and `AbsoluteJoining` `FETCH` (scoped specifically to draft-18 interop, since draft-22 dropped the Fetch Type tag and joining forms).
All new and modified crates are proven `#![never_panics]`, `#![total]`, and memory-bounded in 64-bit Rattle MIR with bidirectional `rs/moq-net` interop and `klaw` verification.

Non-goals:
- Adding any public `moq-net`, `@moq/net`, or `moq-ffi` API for IETF-only `FETCH` features (per `AGENTS.md`, `moq-lite` uses bounded ranges rather than `FETCH`; keep IETF `FETCH` strictly internal to the sans-IO interop core and ignore draft options that add cost without clear benefit).
- Changing `moq-net`'s cache-boundary rules (serve only complete groups and proven boundaries; never invent content, skips, or ends).

## Plan

- **Modular crate split (`<= ~1,000` LOC each):**
  - Build `rattle/ietf_fetch` (splitting sender and receiver or head-fill join coordination into separate `<= ~1,000`-LOC crates if needed) on top of `rattle/ietf_subscribe`, `rattle/ietf_requests` (`PeerRequests`), `rattle/ietf_tracks`, and `rattle/track_engine`, wired into `rattle/moq_ietf_session`.
  - **Draft-20/22/23 primary path:** implement tagless filtered `FETCH` (`FetchType::Filtered`, object stream framing, `(group, object)` range slicing) and `SUBSCRIBE` head-fill stitching (`Join` / `Fill` state machine: pending -> writing -> ready -> tail takeover, or `ended` when the track ends with no tail, dropping only a headless mid-group tail if the head fails/refuses) matching `rs/moq-net/src/ietf/{fetch.rs,publisher/fetch.rs,publisher/subscribe.rs,publisher/advertise.rs,subscriber/plan.rs,subscriber/ingest.rs}` and `js/net/src/ietf/{fetch.ts,fetch_serve.ts,join.ts}`.
  - **Draft-18 joining `FETCH` interop:** where draft-18 interop is supported (`rs/moq-net/src/version.rs`), keep a dedicated bounded `joins` map keyed by each live subscription's **original** `SUBSCRIBE` `RequestId` (matching `rs/moq-net/src/ietf/publisher/subscribe.rs`) rather than looking up `PeerRequests`'s current ID (which `REQUEST_UPDATE` overwrites).
  - Cancellation uses resetting/stopping the request stream (no separate `FETCH_CANCEL` message exists in the supported drafts).
- **MIR proofs (64-bit Rattle MIR only):**
  - Prove `#![never_panics]` and `#![total]` across all new and modified crates.
  - Reuse `PeerRequests` capacity accounting for concurrent peer `FETCH` requests, and prove explicit bounds on in-flight fetch buffers, concurrent fetch state, head-fill waiter queues, and the draft-18 `joins` map.
  - Prove monotonic object delivery within the requested `(group, object)` bounds, no duplicate or missing object across the head-fill / live-tail seam when both succeed, clean single linear stream termination on request-stream reset/stop/error/session close (no leaked request slots or dangling streams), and sans-IO `progress` contracts distinguishing idle, transport write backpressure, peer wait, and local stream capacity.
- **Cross-check, docs, and MIR upload:**
  - Verify with bounded Rattle interpreter cases, translated Rust endpoint tests (debug, release, ASan, Miri), two-endpoint `klaw` schedules (request-stream resets/stops mid-fetch, draft-20/22/23 head-fill vs live-tail arrival orders including tail-before-head and track-end-before-tail, draft-18 joining `FETCH` after `REQUEST_UPDATE`, missing/evicted ranges, capacity exhaustion and reuse), and bidirectional interop against `rs/moq-net`'s IETF driver across supported drafts.
  - Document the explicit trust boundary in `rattle/moq_ietf_session`'s docs: Rattle proves 64-bit MIR only; `mir2rs`, `klaw`, ASan/Miri, and `moq-net` wire interop remain tested only.
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload updated MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and confirm `snek upload --check` and `just ci` pass.

Public API: none (internal sans-IO Rattle core only; add no public `moq-net`, `@moq/net`, or `moq-ffi` API for IETF-only features). Wire: none (matches existing `moq-transport` draft wire format implemented by `rs/moq-net/src/ietf/fetch.rs`).

## Required

- [Port IETF moq-transport full SUBSCRIBE, TRACK_STATUS, late subgroups, and datagrams](/quest/0.24/rattle-sansio-sessions/ietf-subscribe-and-datagrams.md) - `SUBSCRIBE` head fills and draft-18 joining `FETCH` attach to an active IETF subscription

## Related

- [Port remaining sans-IO moq-lite and moq-transport (IETF) session state machines directly in moq-dev/moq](https://github.com/moq-dev/moq/issues/14627) - parent tracking issue (closed by this epic's `README.md`)
- [Prove IETF peer request ownership, bounds, and queue progress](/quest/0.24/rattle-sansio-sessions/ietf-request-table-and-progress-proofs.md) - provides the encapsulated `PeerRequests` table reused for `FETCH` admission and cleanup

## Hosts

- linux - proving Rattle/AnTT contracts and uploading MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
