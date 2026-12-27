# [M] Prove IETF peer request ownership, bounds, and queue progress

## Goal

Encapsulate and prove the IETF `moq-transport` session's peer request table invariants (parity, `< 2^62`, out-of-order cross-stream admission, per-stream strictly increasing updates, active-ID uniqueness across live streams, peer bidirectional stream-share capacity bound, failed-claim preservation, single-entry update replacement, and entry release on every stream-retirement path) and sans-IO request-queue `progress` contracts in 64-bit Rattle MIR inside `moq-dev/moq`'s graduated `rattle/ietf_requests`, `rattle/ietf_tracks`, and `rattle/moq_ietf_session` crates, cross-checked against the interpreter, translated endpoints, `klaw`, and `rs/moq-net` wire interop, without altering runtime semantics or proving liveness via timeouts or peer assumptions.

Non-goals: redesigning `moq_ietf_session`'s runtime behavior beyond what encapsulation requires, claiming translation/interop tests are MIR proofs, adding any public API for IETF-only features, or porting `SUBSCRIBE`/`TRACK_STATUS`/datagrams/`FETCH` (tracked in sibling quests).

## Plan

Supersedes [kixel-ai/rattle2#534](https://github.com/kixel-ai/rattle2/issues/534) (deferred from [kixel-ai/rattle2#458](https://github.com/kixel-ai/rattle2/pull/458)) directly in `moq-dev/moq`. Moves peer request ownership, capacity accounting, and request-queue progress from tested to proven in 64-bit Rattle MIR while keeping the `<= ~1,000`-LOC modular crate layout.

Note on stricter-than-handwritten validation and `GOAWAY`:
- `rattle/moq_ietf_session` (`kixel-ai/rattle2#458`) intentionally enforces active-ID uniqueness across live streams and strictly increasing per-stream update IDs (`INVALID_REQUEST_ID`) using the bounded live stream table (zero unbounded peer memory), matching the IETF draft's request-ID rules, whereas the hand-written `rs/moq-net/src/ietf/control.rs` and `js/net/src/ietf/connection.ts` drivers deliberately accept reused IDs to avoid per-stream tracking. Keep `rattle/moq_ietf_session`'s stricter proven behavior and document this deliberate divergence from the hand-written `Control::accept`.
- `rattle/moq_ietf_session` targets `Version::Draft23` where `GOAWAY` carries `new_session_uri` and `timeout` (`rs/moq-net/src/ietf/goaway.rs` notes draft-22 removed the draft-18 `request_id` cutoff); `hear_goaway` and `peer_goaway` are already in the graduated base. If draft-18 `GOAWAY` request-ID cutoff admission (`rs/moq-net/src/ietf/control.rs`) is added later for draft-18 interop, `PeerRequests` can track the `going_away` high-water mark (`peer_next`) alongside live entries.
- Because `update` replaces a stream's stored ID with the latest `REQUEST_UPDATE` ID, any draft-18 joining `FETCH` (which references the original `SUBSCRIBE` `RequestId`) must resolve subscriptions through its own bounded `joins` map keyed by the original subscription ID rather than through `PeerRequests` (recorded in [ietf-fetch.md](/quest/0.24/rattle-sansio-sessions/ietf-fetch.md)).

1. **Encapsulate `PeerRequests` with ghost invariants in `rattle/ietf_requests`:**
   - Factor the bare `peer_requests: BTreeMap<u64, Peer>` out of `rattle/moq_ietf_session` (`src/session.rt` and `claim_peer`/`claim_update`/`disown` in `src/hear.rt`) into an encapsulated `PeerRequests` type with ghost invariants inside `rattle/ietf_requests` (preserving per-stream bounded `Updates` tracking, matching `MAX_REQUEST_UPDATES = 16` in `rs/moq-net/src/ietf/request_update.rs`). Keeping the state model and proofs in `rattle/ietf_requests` keeps crate sizes manageable and lets `rattle/ietf_namespaces`, [ietf-subscribe-and-datagrams.md](/quest/0.24/rattle-sansio-sessions/ietf-subscribe-and-datagrams.md), and [ietf-fetch.md](/quest/0.24/rattle-sansio-sessions/ietf-fetch.md) reuse the proven table without duplicating proofs.
2. **Define and prove the `PeerRequests` state model and transitions in AnTT:**
   - Define one AnTT state model for `PeerRequests` and prove `new`, `claim`, `update`, and `retire` against that invariant:
     - Every stored entry has the peer's parity and is `< REQUESTS_END` (`2^62`).
     - Out-of-order arrivals across distinct streams are admitted.
     - Active request IDs are unique across all live streams (`stream_a != stream_b -> id_a != id_b`).
     - Table size is bounded by the live stream-share capacity (`len <= cap`, matching `claim_peer`'s `share * 2` bound covering both peer-opened streams and peer updates on our `PUBLISH` streams).
     - `claim` rejects invalid parity / `>= 2^62`, collisions with any live stream's current ID, or full capacity, leaving the entire map unchanged on failure.
     - `update` requires an existing entry for the owning stream, requires `new_id > previous` (strictly increasing per stream) with peer parity, `< 2^62`, and no collision with another live stream's current ID, replaces only that stream's entry without changing any other entry or total size, and leaves the map unchanged on failure.
     - `retire` removes only the retired stream's entry, decreasing count when present and preserving all other entries.
   - Tie `Session::Whole` in `rattle/moq_ietf_session/specs/Lib.antt` to `PeerRequests` and `streams` so the release points (`forget` and `close`) prove entry release with no leaked slots. On refused-track and invalid-filter paths in `hear_request` where `claim_peer` runs before `refuse`, prove conditional release under the existing runtime semantics: the entry remains bound to that stream while its receive half is open (`!is_deaf`), and is guaranteed to be released once `Stream::is_over` holds and `Due::Over` drives `forget` (or when `close` tears down the session), without modifying `refuse` or assuming the peer sends `FIN`/`RESET`.
3. **State and prove sans-IO request-queue `progress` contracts:**
   - State and prove sans-IO `progress` contracts for the request/update queue in `rattle/moq_ietf_session` (and `rattle/ietf_tracks` where owned), explicitly distinguishing:
     - (a) nothing owed (drained/idle),
     - (b) blocked on transport write room (waiting for `wrote`/backpressure),
     - (c) waiting on peer input or answer,
     - (d) waiting on local stream capacity or active group streams (`Publication::pump` returning `Crowded` or `Idle` while `live() > 0`), and
     - (e) waiting on the session's own grace timer (`Subscription::settled`).
   - Never prove liveness via a timeout or by assuming the peer eventually writes.
4. **Cross-check, update docs, and upload MIR:**
   - Add/extend bounded interpreter cases (`rattle/moq_ietf_session/src/cases.rt`), translated endpoint tests (debug, release, ASan, Miri), `klaw` scenes covering capacity exhaustion followed by reuse and updates interleaved across streams, and bidirectional wire interop against `rs/moq-net`'s IETF driver.
   - Update `rattle/moq_ietf_session`'s proven-vs-tested documentation to move peer-request ownership/bounds and request-queue progress from tested to **Proven** (about 64-bit Rattle MIR only), keeping `mir2rs` translation, `klaw`, ASan/Miri, and `moq-net` wire interop explicitly **Tested**.
   - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload updated MIR objects to `https://mir.moq.dev` via `snek upload` (`SNEK_R2_*` from `bws`), and confirm `snek upload --check` and `just ci` pass.

Public API: none. Wire: none.

## Required

- [Graduate base moq_track, moq_session, and moq_ietf_session Rattle crates into moq](/quest/0.24/rattle-sansio-sessions/graduate-base-cores.md) - moves `rattle/moq_ietf_session`, `rattle/ietf_requests`, and `rattle/ietf_tracks` into `moq-dev/moq`

## Related

- [Port remaining sans-IO moq-lite and moq-transport (IETF) session state machines directly in moq-dev/moq](https://github.com/moq-dev/moq/issues/14627) - parent tracking issue (closed by this epic's `README.md`)
- [Prove peer request ownership, bounds and queue progress in the IETF session](https://github.com/kixel-ai/rattle2/issues/534) - retired upstream `rattle2` issue superseded here
- [Prove bounded re-asks, no duplicate delivery, and no stranded readers for moq-lite followed tracks](/quest/0.24/rattle-sansio-sessions/lite-ranges-asked-proofs.md) - parallel `moq-lite` session proof quest
- [Port IETF moq-transport full SUBSCRIBE, TRACK_STATUS, late subgroups, and datagrams](/quest/0.24/rattle-sansio-sessions/ietf-subscribe-and-datagrams.md) - reuses encapsulated `PeerRequests`
- [Port IETF moq-transport filtered FETCH, SUBSCRIBE head fills, and draft-18 joining FETCH](/quest/0.24/rattle-sansio-sessions/ietf-fetch.md) - reuses encapsulated `PeerRequests`

## Hosts

- linux - proving Rattle/AnTT contracts and uploading MIR with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
