# [M] Port IETF moq-transport full SUBSCRIBE, TRACK_STATUS, late subgroups, and datagrams

## Goal

Extend `moq-dev/moq`'s graduated `rattle/moq_ietf_session` and `rattle/ietf_tracks` crates (with new `<= ~1,000`-LOC helper crates such as `rattle/ietf_subscribe` and `rattle/ietf_datagrams`) to cover full `SUBSCRIBE` / `SUBSCRIBE_OK` / `PUBLISH_DONE` (formerly `SUBSCRIBE_DONE`; `rs/moq-net/src/ietf/publish.rs`), `TRACK_STATUS`, track aliases, group timestamps, late-starting subgroups, request-carried `AUTHORIZATION TOKEN` / in-band `REQUEST_UPDATE` token renewal, `SUBSCRIBE` head-fill handoff hooks for draft-20/22/23 live joins, and IETF datagrams over `rattle/track_subscriber`, `rattle/track_datagrams`, `rattle/ietf_setup`, and the proven `PeerRequests` table in `rattle/ietf_requests`, targeting `Version::Draft23` (and draft-20/22 wire compatibility where shared), all proven `#![never_panics]`, `#![total]`, and memory-bounded in 64-bit Rattle MIR with bidirectional `rs/moq-net` interop and `klaw` verification.

Non-goals:
- Adding any public `moq-net`, `@moq/net`, or `moq-ffi` API for IETF-only features (per `AGENTS.md`, port only the internal sans-IO state machines needed so the single-source Rust+TS Rattle core can replace `rs/moq-net/src/ietf/` and `js/net/src/ietf/`, ignoring IETF draft features that add cost without clear benefit).
- Porting `FETCH` streams and head-fill fetch execution (handled by [ietf-fetch.md](/quest/0.24/rattle-sansio-sessions/ietf-fetch.md)).
- Re-porting `SETUP`, `GOAWAY`, or `PUBLISH_NAMESPACE` / `SUBSCRIBE_NAMESPACE` / `SUBSCRIBE_TRACKS` / `PUBLISH` (already landed in `rattle/moq_ietf_session`, including [kixel-ai/rattle2#536](https://github.com/kixel-ai/rattle2/pull/536)).

## Plan

- **Modular crate split (`<= ~1,000` LOC each):**
  - Build `rattle/ietf_subscribe` and `rattle/ietf_datagrams` plus targeted extensions in `rattle/ietf_tracks` and `rattle/moq_ietf_session` on top of `rattle/ietf_setup`, `rattle/ietf_requests` (`PeerRequests`), `rattle/track_subscriber`, and `rattle/track_datagrams`.
  - Target `Version::Draft23` (`rattle/ietf_tracks/src/wire.rt`) and shared draft-20/22 wire mechanics matching `rs/moq-net/src/ietf/` (`subscribe.rs`, `publish.rs` `PublishDone`, `publisher/subscribe.rs`, `publisher/advertise.rs`, `subscriber/plan.rs`, `subscriber/ingest.rs`, `subscriber/datagrams.rs`, `datagram.rs`, `group.rs`, `track.rs`, `token.rs`, `request_update.rs`) and `js/net/src/ietf/` (`aliases.ts`, `datagram.ts`, `subscribe.ts`, `subscriber.ts`, `publisher.ts`, `timestamp.ts`, `track.ts`, `token.ts`, `join.ts`) against `moq-dev/moq` `main` when this quest starts.
  - Handle request-carried `AUTHORIZATION TOKEN` parameters (`rs/moq-net/src/ietf/token.rs`, inline value only since `MAX_AUTH_TOKEN_CACHE_SIZE` is 0) and bounded per-stream `REQUEST_UPDATE` renewal queues (`MAX_REQUEST_UPDATES = 16`, `rs/moq-net/src/ietf/request_update.rs`, ending only the offending request on overflow rather than closing the session).
  - Expose the subscription-side `Largest` anchor and live-tail handoff state so [ietf-fetch.md](/quest/0.24/rattle-sansio-sessions/ietf-fetch.md) can stitch draft-20/22/23 `SUBSCRIBE` head fills (and draft-18 joining `FETCH` if enabled) onto the active subscription without duplicating group producers.
  - Keep every IETF-specific concept internal to `rattle/moq_ietf_session` and its helper crates; do not expose IETF-only track aliases, subgroup IDs, or `TRACK_STATUS` knobs in public `moq-net`, `@moq/net`, or `moq-ffi` APIs.
- **MIR proofs (64-bit Rattle MIR only):**
  - Prove `#![never_panics]` and `#![total]` across every new and modified crate.
  - Reuse `PeerRequests` from `rattle/ietf_requests` for all peer `SUBSCRIBE` / `TRACK_STATUS` / `REQUEST_UPDATE` admission and stream-retirement cleanup.
  - Prove explicit peer memory bounds on track-alias tables, late-starting subgroup tables, datagram tables, pending token-renewal queues, and waiting groups held before track-name/alias resolution, single linear stream termination on `PUBLISH_DONE`/reset/close, and sans-IO `progress` contracts distinguishing idle, transport write backpressure, peer wait, and local stream capacity.
- **Cross-check, docs, and MIR upload:**
  - Verify with bounded Rattle interpreter cases, translated Rust endpoint tests (debug, release, ASan, Miri), two-endpoint `klaw` schedules (reordered and late-starting subgroups, alias reuse/conflicts, `TRACK_STATUS` queries, in-band token renewal and `MAX_REQUEST_UPDATES` overflow, stream/buffer exhaustion, datagram drops), and bidirectional interop against `rs/moq-net`'s IETF driver.
  - Document the explicit trust boundary in `rattle/moq_ietf_session`'s docs: Rattle proves 64-bit MIR only; `mir2rs`, `klaw`, ASan/Miri, and `moq-net` wire interop remain tested only.
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload updated MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and confirm `snek upload --check` and `just ci` pass.

Public API: none (internal sans-IO Rattle core only; add no public `moq-net`, `@moq/net`, or `moq-ffi` API for IETF-only features). Wire: none (matches existing `moq-transport` draft wire format implemented by `rs/moq-net/src/ietf/`).

## Required

- [Prove IETF peer request ownership, bounds, and queue progress](/quest/0.24/rattle-sansio-sessions/ietf-request-table-and-progress-proofs.md) - provides the encapsulated, proven `PeerRequests` table in `rattle/ietf_requests` reused by `SUBSCRIBE` and `TRACK_STATUS`

## Related

- [Port remaining sans-IO moq-lite and moq-transport (IETF) session state machines directly in moq-dev/moq](https://github.com/moq-dev/moq/issues/14627) - parent tracking issue (closed by this epic's `README.md`)
- [Port IETF moq-transport filtered FETCH, SUBSCRIBE head fills, and draft-18 joining FETCH](/quest/0.24/rattle-sansio-sessions/ietf-fetch.md) - follow-up quest stitching `SUBSCRIBE` head fills and `FETCH` onto active IETF subscriptions

## Hosts

- linux - proving Rattle/AnTT contracts and uploading MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
