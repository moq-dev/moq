# [M] Stream in-progress and out-of-order pull groups in Rattle core

## Goal

Upgrade `rattle/fetch_coalesce`, `rattle/track_bridge`, and `rattle/track_reader` (keeping `rattle/group_cache`'s proven budget and honesty invariants intact, plus updating `cache_cases`, `bridge_cases`, and keeping existing wire harnesses compiling and passing with refreshed MIR) so historical and bounded pulls follow `VISION.md`'s **stream everything, never block** rule: out-of-order group delivery across a shared lane, frame-by-frame streaming of in-progress pulled groups before they finish arriving from upstream (bounded by flow-control backpressure and resuming mid-group at `Position(key, k)` on upstream loss), streaming open live groups through bounded subscriptions (`End != None`) until `GROUP_END` / `GROUP_END_AT` (or bare `FIN`), and unified permanent-vs-retryable drop semantics.

Non-goals: refactoring `rattle/moq_lite08*` or `rattle/kixel_moq` wire framing onto unified `SUBSCRIBE` (handled next in [wire-lite08-unified-subscribe.md](/quest/0.23/moq-net-redesign/wire-lite08-unified-subscribe.md)), changing `rattle/moq_wire_ietf` or `rattle/moq_wire_lite{,06,07}` wire bytes or reworking legacy `0.22` (`moq-lite-01..07`) upstream pull buffering in `rattle/moq_wire_lite/src/fetch.rt` (which remains a legacy-compat boundary for published versions), or cutting `rs/moq-net` over.

## Plan

Runs in parallel with [spec-lite08-unified-subscribe.md](/quest/0.23/moq-net-redesign/spec-lite08-unified-subscribe.md) (ahead of [wire-lite08-unified-subscribe.md](/quest/0.23/moq-net-redesign/wire-lite08-unified-subscribe.md)).

Decided 2026-12-29 (maintainer, `/quest-plan`):
- ✅ Eliminate both inter-group and intra-group HoLB in Rattle core pulls: deliver cached and out-of-order upstream groups immediately without blocking on missing/slower keys, and stream frames of in-progress pulled groups immediately to all readers sharing a lane before the upstream group completes (rejected: keeping group-granular buffering in `fetch_coalesce` / `group_cache`).
- ✅ Stream open live groups directly through bounded subscriptions (`End != None`) until `GROUP_END` / `GROUP_END_AT` or bare `FIN`, rather than snapshotting them as `Incomplete` (rejected: truncating open groups on bounded reads).
- ✅ Keep `End = Key(K) | BeforeKey(K) | Time(T)` waiting live until `End` (matching `rattle/track_reader/src/subscription.rt`), while `End = Latest | BeforeLatest` resolves immediately to the current live edge; cold-relay historical backfill pulls clamp their upstream bound to `End::BeforeKey(min(cap, live_key))` (using `End::BeforeLatest` only when the reader set no key bound, and learning the live edge from `Largest Key` in `SUBSCRIBE_OK` when unknown) so `fetch_coalesce`/`Past` never stall past the live edge.
- ✅ Drop `max_groups` from the core pull/locate path and support wire-internal `Mode::Info` span/metadata probes directly alongside unified `Permanent` (proven empty, cacheable) vs `Retryable` (dropped/evicted/unservable, never cached as empty) drop spans.

### Core changes

- **Out-of-order lane accounting (`rattle/fetch_coalesce`):**
  - Remove the monotonic arrival assumption in `Coalescer::passed` (`rattle/fetch_coalesce/src/coalesce.rt:333-346`, where `Order::Ascending if is_group` advanced `lane.at` past unreceived lower keys and `Order::Descending if is_group` shrank `lane.end` past unreceived higher keys).
  - Track delivered/dropped keys per lane without assuming arrival order (shrinking `lane.at` / `lane.end` only at contiguous covered edges, or tracking covered intervals per lane via a bounded `RangeMap`), so receiving group 8 and 7 while group 5 is still arriving never drops 5/6 from the lane and never causes duplicate upstream requests when new readers join.
  - Ensure cold-relay historical backfill spans sent upstream use `End::BeforeKey(min(cap, live_key))` (using `End::BeforeLatest` only when the reader set no key bound, and taking the live edge from `Largest Key` in `SUBSCRIBE_OK` when unknown rather than relying on a clamped `Resolved End`) so upstream bounded `SUBSCRIBE` never pulls unneeded groups beyond `cap` and never stalls waiting for future groups past the live edge.
- **Frame-by-frame streaming, backpressure, and mid-group loss recovery (`rattle/fetch_coalesce`, `rattle/track_bridge`, `rattle/track_reader`):**
  - Extend `FetchHandler` / `Answer` (in `rattle/fetch_coalesce/src/handler.rt`) to carry streaming group lifecycle events (`GroupOpen { key, prev, frame_start }`, `GroupFrame { key, frame }`, `GroupEnd { key, state }`) alongside `Resolved`, `Drop { from, to, permanent }`, `End`, and `Failed`.
  - Hold currently-arriving pulled groups in a bounded in-flight group table (sharing `StreamSlab`, enforcing the `32 MiB` single-frame ceiling, and capping concurrent in-flight groups per track/lane) so every arriving frame fans out immediately to all readers sharing that lane (including late joiners reading frames already buffered plus new frames live) with zero intra-group HoLB.
  - **Backpressure first, front shedding only as last resort:** Bound in-flight pulled group memory primarily by withholding upstream flow-control / stream credit (`FetchHandler` pull backpressure) until readers drain buffered frames. Retain frames until `GroupEnd` whenever the in-flight buffer has room (so normal-sized groups stay `first_frame == 0`, serve late joiners frames `0..k`, and seal into `GroupCache` on finish); free frames already drained by every current reader on the lane ONLY when the in-flight buffer is full and space is needed so a slow reader replaying a group larger than the buffer (e.g. a `100 MiB` `moq_json::stream` single-group archive log) streams end-to-end without stalling or getting falsely `Evicted` (simply streaming through uncached because `first_frame > 0` once drained). Shed undrained front frames (`first_frame += 1`) on an in-flight pulled group ONLY as a stated last resort when one stalled reader lags past the buffer limit on a shared lane (or on an open live group exceeding its live sliding window).
  - **Mid-group upstream loss recovery:** Extend `Span` and `FetchHandler::open` to carry an optional `frame_start` (`Start::Position { key, frame }`). When an upstream session drops after frames `0..k` of an in-flight pulled group have already been forwarded downstream, the lane resumes that group on the next route at `Position(key, k)` and continues streaming frames `k..N` seamlessly without truncation or duplicate frames (keeping `first_frame == 0` intact if the relay still holds `0..k`, or sealing as `first_frame > 0` uncached if front-shed).
  - On `GroupEnd`, seal intact `first_frame == 0` groups into `GroupCache` unchanged so `rattle/group_cache`'s proven `budget.used == specs.billed entries`, `first_frame == 0`, and `Honest` invariants stay intact (with in-flight buffers explicitly bounded and proven `#![never_panics]` / `#![total]`).
  - Keep `Group::new` / `Incomplete::Declared` vs `Incomplete::Truncated` rules intact (Settled Decision #9 in [README.md](/quest/0.23/moq-net-redesign/README.md)): upstream bare `FIN` seals as `Incomplete::Truncated`, authoritative local writers / `FetchHandler`s seal as `Incomplete::Declared`, and front-shed (`first_frame > 0`) pulled groups stream cleanly to active readers without polluting `GroupCache`.
- **Open live groups, ordered IETF mode, and `Max Delay` exemption (`rattle/track_bridge`, `rattle/track_reader`):**
  - When a bounded subscription (`End != None`, e.g. `End = Latest`, `End = Key(G)`, or future `End = Time(T)`) covers a group that is still open in `LiveTrack`, stream frames directly from `LiveTrack` until `GROUP_END` / `GROUP_END_AT` (or bare `FIN` / skip) rather than snapshotting held frames as `Incomplete`.
  - Allow `TrackReader` / `Past` to expose concurrent streaming groups (cached groups, live open groups, and in-flight upstream pulled groups) out of order as frames become ready for live readers and uni-stream `GROUP` adapters (`moq_lite08`, `moq_wire_lite07`), while **preserving `Past`'s ordered delivery mode (`is_next` at `rattle/track_reader/src/past.rt:683`) for single-stream IETF `FETCH` replies (`rattle/moq_wire_ietf/src/reply.rt:152`)**.
  - Verify `Max Delay` applies only to live delivery at or above the spec's live threshold (`G` for an open-ended `Start = Position(G, k)` failover subscription, otherwise the live edge resolved at join), never expiring historical groups strictly below that threshold or snapshot-bounded (`End = Latest | BeforeLatest`) pulls.
  - Unify `Skipped` and `Gone` into a single drop event carrying `permanent: bool` (`Permanent` = proven empty / cached in ledger & `GroupCache`; `Retryable` = dropped / evicted / unavailable for this subscription only, never cached as empty).
- **Keep sibling adapters green (`rattle/moq_wire_ietf`, `rattle/moq_wire_lite*`, `rattle/moq_lite08`):**
  - Update adapter call sites in `moq_wire_ietf`, `moq_wire_lite{,06,07}`, and `moq_lite08` (keeping `moq_lite08`'s existing tests compiling and passing until [wire-lite08-unified-subscribe.md](/quest/0.23/moq-net-redesign/wire-lite08-unified-subscribe.md) deletes its `FETCH` layer, and leaving `rattle/moq_wire_lite/src/fetch.rt`'s legacy `0.22` upstream pull path intact) so `main` stays green at every commit.
- **MIR proofs, tests, and MIR upload:**
  - Preserve `#![never_panics]` and `#![total]` across all touched crates, prove bounded in-flight group/frame buffers, slab release on cancel/drop/close (zero leaks under ASan/Miri), and out-of-order lane accounting.
  - Add deterministic and `klaw` schedule tests in `cache_cases` and `bridge_cases` verifying:
    1. Cached group 5 streams immediately while missing group 4 is pulled upstream.
    2. Partial group 5 streams frame 0 immediately while groups 8 and 7 arrive out of order and complete ahead of 5.
    3. A second reader joining mid-group shares the in-flight pulled group (reading frames `0..k` then streaming `k..N`) with zero duplicate upstream requests.
    4. Slow reader replaying a large pulled group (exceeding the default 32 MiB live window) completes without `Evicted` via upstream backpressure, while a stalled reader on a shared lane sheds without starving healthy readers.
    5. Mid-group upstream session loss after frame `k` resumes on the next route at `Position(key, k)` and finishes without truncation or duplicate frames.
    6. Bounded `End = Latest` streams an open live group to `GROUP_END`, future `End = Time(T)` waits live until `T`, and `Max Delay` never expires historical groups strictly below the live threshold (`G` for an open-ended `Position(G, k)` failover, otherwise the live edge at join) while expiring stale live/reconnect backlog at or above it.
    7. Ordered `Past` mode for single-stream IETF `FETCH` replies still emits groups strictly in order (`ietf_cases` green).
    8. `Permanent` drops mark empty gaps and cache as skipped, while `Retryable` drops never poison cache or ledger as empty.
  - Document any updated proven-vs-tested boundaries in `rattle/README.md`, run `snek prove --write` and `snek upload` (`SNEK_R2_*` from `bws`) for all affected harnesses, and pass `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, ASan, Miri (on touched harnesses), and `just ci`.

Public API: none. Wire: none.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Related

- [Unify moq-lite-08 and kixel-00 onto streaming SUBSCRIBE without FETCH](/quest/0.23/moq-net-redesign/spec-lite08-unified-subscribe.md) - normative wire specification running in parallel
- [Refactor moq_lite08 and kixel_moq to unified streaming SUBSCRIBE](/quest/0.23/moq-net-redesign/wire-lite08-unified-subscribe.md) - wires unified `SUBSCRIBE` and uni `GROUP` streaming onto this core
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - ships these crates in `rs/moq-net`

## Hosts

- linux - proving Rattle crates, MIR upload, ASan, and Miri run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
