# [M] Decide how held claim requests move across relays

## Goal

Decide whether and how an unanswered request routed through a prefix claim moves to a better claim across relays, then carry out the chosen option (or delete this quest if status quo wins).

## Plan

### Problem

A demand-holding service (such as the pipe coordinator in [kixel-ai/kixel.ai#438](https://github.com/kixel-ai/kixel.ai/pull/438)) claims a prefix at a very high cost and leaves each `origin::Request` (`rs/moq-net/src/model/origin.rs:7408`) unanswered until a cheaper worker claims the same prefix or a hold bound expires.

Within one origin, moving a pending request already works: `FrontServe` stays unresolved while the holder withholds its answer, `FrontServe::select` (`rs/moq-net/src/model/origin.rs:4962`) picks the cheaper claim when it appears, `Front::selected` (`rs/moq-net/src/model/front.rs:482`) replaces `upstream` and asks the new claim, and the holder observes `Request::poll_unwanted` (`rs/moq-net/src/model/origin.rs:7478`).

Across relays, it does not:

- A session serving a remote claim calls `request.serve(&source)` immediately when a request arrives (`rs/moq-net/src/lite/subscriber.rs:14204`, `rs/moq-net/src/lite/subscriber/routed.rs:912-952`), before sending anything on the wire.
- `Consumer::request` (`rs/moq-net/src/model/origin.rs:8545-8548`) therefore resolves optimistically (`Action::Resolve`, `rs/moq-net/src/model/origin.rs:5387-5406`) to the holder claim's `Identity`, stamping `broadcast::Info::identity` (`rs/moq-net/src/model/broadcast.rs:66`, `1145`; `Lookup::hand_out`, `rs/moq-net/src/model/origin.rs:7569`).
- Subsequent `TRACK` (`rs/moq-net/src/lite/subscriber.rs:15943`) and pipelined `SUBSCRIBE` (`rs/moq-net/src/lite/subscriber.rs:14957`, `15613`, `14629`) messages carry that pinned `Identity` and claiming `Node`.
- In `drafts/draft-lcurley-moq-lite.md`, a non-empty `Identity` pins that stream (`UNROUTABLE` if absent, lines 701-702), `Node` pins forwarding to that claimant (lines 381-383), `TRACK_INFO` carries no `Identity` (line 720), and Resolution rule 2 states that refusals never fall through to shorter prefixes and are never retried on sibling claims (line 402; see also line 1115).
- Each intermediate relay's `lite::Publisher` (`rs/moq-net/src/lite/publisher.rs:186-223`, `1965-1973`) resolves through `origin.lookup(path, identity)`, keeping the unanswered request pinned to the holder at every hop.

Today's stopgap has the holder watch for a cheaper claim, refuse held requests `Unroutable` in paced batches, rely on [moq-dev/moq#10450](https://github.com/moq-dev/moq/pull/10450) (`FrontServe::select` judging `superseded` over `Horizon::default()` at `rs/moq-net/src/model/origin.rs:4998` and `Front::claim_lost` at `rs/moq-net/src/model/front.rs:832`, `923`, `932`) so relays propagate the refusal instead of stranding it, and have the requester resolve the path anew. JS parity for `claim_lost` is tracked separately in [js-claim-refused-exact-route](/quest/m3/js-claim-refused-exact-route.md).

### Milestone placement

Placed in `m2` because Options 1 and 2 change `moq-lite-07-wip`, which is only open until [lite-07 finalization](/quest/m2/lite07-finalize.md) freezes the wire for `0.22.0` (`quest/README.md`: a change to `lite-07-wip` counts as breaking). Keeping the decision in `m2` prevents finalizing `moq-lite-07` before the maintainer picks an option:

- If Option 4 (status quo) is picked, delete this quest (`quest rm`) with no cut delay.
- If Option 3 (additive API) is picked, move this quest (`quest mv`) to `m3` for a post-`0.22.0` patch.
- If Option 1 or Option 2 (wire change) is picked, keep it in `m2` and add it to [lite-07 finalization](/quest/m2/lite07-finalize.md)'s `Required` list.

### Options

#### Option 1: Unpinned `TRACK`, re-resolved while unanswered (lite-07 wire change, size `[L]`)

A requester that reached a path through a claim sends `TRACK` with empty `Identity`, `Minted = 0`, and `Node = 0` (already syntactically legal at `drafts/draft-lcurley-moq-lite.md:695-701`). While a `TRACK` stream is unanswered, any relay along the path MAY re-resolve it when a strictly better claim covers the path: cancel the upstream `TRACK` and open a new one to the winner. `TRACK_INFO` (`drafts/draft-lcurley-moq-lite.md:720`) gains the answering `(Identity, Minted)`, so the requester learns the broadcast's true identity from the answer rather than from optimistic resolution.

- **Wire and draft impact**:
  - Add `(Identity, Minted)` to `TRACK_INFO` (`drafts/draft-lcurley-moq-lite.md:720`, `rs/moq-net/src/lite/track.rs:81`, `js/net/src/lite/track.ts:78`). Because `TRACKS_ADD` embeds `TRACK_INFO` (`drafts/draft-lcurley-moq-lite.md:753`), either decouple the shared payload or omit/validate identity inside `TRACKS_ADD`. Consider `DATAGRAMS_INFO` (`drafts/draft-lcurley-moq-lite.md:965`) for parity if datagram tracks can also open unpinned through claims.
  - Clarify Resolution rule 2 (`drafts/draft-lcurley-moq-lite.md:402`): explicit refusals from the winning claim remain terminal, while *unanswered* unpinned requests MAY move to a strictly better covering claim (and a refusal from a claim already superseded in flight is moot, matching `FrontServe::standing` at `rs/moq-net/src/model/origin.rs:5043`).
  - Note interaction with [moq-dev/moq#10443](https://github.com/moq-dev/moq/issues/10443) (keeping a claim's routing identity stable while each job's exact route uses its own identity): returning the answering identity in `TRACK_INFO` also lets an unpinned `TRACK` learn a job route's distinct identity directly.
- **Rust, JS, and interop work**:
  - `rs/moq-net`: wire codecs (`lite/track.rs`), `lite::Publisher` (`RequestServe` / `TrackInfoServe` in `lite/publisher.rs:1965-1973`, `2167`) supporting re-resolution on unanswered unpinned requests, `lite::Subscriber` (`lite/subscriber.rs:15613`, `15943`) disabling 0-RTT `SUBSCRIBE` pipelining while unpinned (or re-pinning only after `TRACK_INFO`), and `model/origin.rs` + `model/front.rs` + `model/broadcast.rs` handling an unpinned `Front` whose `broadcast::Info::identity` (`broadcast.rs:66`) is not known at `Consumer::request` return time.
  - `js/net`: mirror wire changes in `js/net/src/lite/track.ts:35-78`, `publisher.ts:984`, `2894`, `subscriber.ts:2089`, `origin.ts:929`, and `resume.ts`.
  - `moq-ffi` and bindings if `broadcast::Info::identity` semantics change (becomes late-bound instead of fixed at resolution).
  - Interop and verification: `just test interop --all`, `just drafts check`, and `lite07-wire-invariants` proofs before `lite-07` freezes.
- **Worst cases**:
  - **Herd of held requests moving at once (critical)**: unlike holder-paced release, every relay holding unanswered `TRACK`s moves all of them simultaneously the instant a single worker's `ANNOUNCE_START` arrives. A worker with small capacity (for example, 4 slots) receives 1,000 `TRACK`s in one burst and rejects 996 with an application no-capacity error. Under rule 2, those refusals are terminal, killing 996 requests that should have stayed held for the next worker.
  - **Loss of 0-RTT pipelining**: `rs/moq-net/src/lite/subscriber.rs:15613-15617` and `14629-14644` pipeline `SUBSCRIBE` alongside `TRACK` (`drafts/draft-lcurley-moq-lite.md:234`, `243`). An unpinned pipelined `SUBSCRIBE` could resolve to a different worker than `TRACK` during a claim switch, splicing metadata and groups across identities; preventing this forces unpinned claim reads to wait an extra RTT for `TRACK_INFO` before opening `SUBSCRIBE`.
  - **Cache and identity splicing**: `broadcast::Info` (`rs/moq-net/src/model/broadcast.rs:38-66`) is currently immutable for the handle's lifetime, and `OriginState::fronts` (`rs/moq-net/src/model/origin.rs:8644`) deduplicates fronts by `(absolute, horizon, pin)` and winning identity. Opening multiple tracks concurrently on one unpinned `broadcast::Consumer` (such as catalog + media, or `text`/`json`/`status`) risks landing tracks on two different workers unless the front locks its identity on the first `TRACK_INFO` and cancels/re-pins sibling queries. Relay `#trackInfo` caches (`js/net/src/lite/publisher.ts:984`) must also not key across identities before lock-in.
  - **Flapping claims**: a worker that claims, fills, and withdraws causes every relay hop to cancel and re-open every pending `TRACK` on each flap, amplifying control churn across the relay tree without per-hop dampening.
  - **Duplicated instances**: cancelling an upstream `TRACK` on a route improvement can race a worker's `TRACK_INFO` in flight; the worker has already started the job while the relay discards the answer and opens a second `TRACK` on another worker.
  - **Full worker refusing at once**: an explicit refusal (such as no-capacity) is still terminal under rule 2, so any request that lands on a worker right as it fills fails rather than re-holding.
  - **Stale or partitioned claims**: a relay seeing a stale cheaper claim forwards there and waits until the route withdraws or fails `UNROUTABLE`, then re-resolves back to the holder.
  - **Bounded total wait**: moving between a worker and a holder (or across holders) resets the holder's local hold timer; the wire carries no remaining deadline, so the requester must still enforce its own total timeout.
  - **`moq-transport` compatibility**: `moq-transport` has no `Identity` on `SUBSCRIBE`/`TRACK_STATUS`/`SUBSCRIBE_OK` (`rs/moq-net/src/ietf/subscriber.rs:3052`, `3399`). An IETF bridge mints an identity per namespace and cannot report the origin's true answering identity or distinguish same-identity failover from a worker move.

#### Option 2: Explicit redirect or "moved" refusal (lite-07 wire change, size `[M]`-`[L]`)

Add a retryable stream error code in `moq-lite`'s `0x30`-`0x3F` range (`0x3C`, next free after `0x3B UNAUTHORIZED` in `drafts/draft-lcurley-moq-lite.md:208` and `rs/moq-net/src/error.rs:254`), e.g. `MOVED` (or `REROUTE`). A holder resets an unanswered `TRACK`/`SUBSCRIBE` with `MOVED` when it paces a request off to a worker.

There are two sub-variants:

- **2a (Relay-side re-resolution on `MOVED`)**: a relay seeing `MOVED` on an unanswered request re-resolves the path locally. Because the requester's `broadcast::Consumer` was pinned to the holder's identity, moving to a worker's identity at an intermediate relay *still* requires unpinned `TRACK` + `TRACK_INFO` carrying `Identity` (nearly all of Option 1's wire, pipelining, and front-immutability cost), plus a new retryable error code. Its main advantage over Option 1 is keeping holder-side batch pacing.
- **2b (Requester-side re-resolution on `MOVED`)**: relays propagate `MOVED` back to the requester without stranding (never re-resolving onto a different identity mid-hop), and the requester re-resolves the path. Keeps `TRACK_INFO` unchanged, keeps `broadcast::Info::identity` immutable, keeps 0-RTT `TRACK`+`SUBSCRIBE` pipelining, and keeps holder-side pacing.

Weighed against reusing `UNROUTABLE` (`0x36`, `rs/moq-net/src/error.rs:179`, `248`) plus `Front::claim_lost` (`rs/moq-net/src/model/front.rs:923`):

- `UNROUTABLE` is overloaded (no route exists, upstream session ended, claim retracted, or holder handed off). `Front::strands` (`rs/moq-net/src/model/front.rs:832`, `915`) parks `UNROUTABLE` until `superseded` flips `claim_lost`, and the requester still cannot tell a genuine absence from a holder handoff when `UNROUTABLE` beats the worker's `ANNOUNCE_START` to the requester.
- `MOVED` cleanly disambiguates intentional handoff from absence even before the worker's `ANNOUNCE_START` arrives, telling the requester to wait for the route table to move rather than fail immediately.
- However, both 2a and 2b reverse lite-07's explicit design decision to remove retryable refusals (`drafts/draft-lcurley-moq-lite.md:402`, `1115`: "Removed `NO_CAPACITY` and re-resolution; every refusal is terminal").

- **Wire and draft impact**: allocate `0x3C` in `drafts/draft-lcurley-moq-lite.md` Stream Error Codes (lines 187-209), amend Resolution rule 2 (line 402) to allow `MOVED` before first response with a mandatory retry bound, and (for 2a only) add `Identity` to `TRACK_INFO`.
- **Rust, JS, and interop work**: add `StreamError::Moved` in `rs/moq-net/src/error.rs`, wire mapping in `rs/moq-net/src/lite/`, `js/net/src/lite/error.ts`, `Front` propagation without stranding in Rust and JS, `moq-ffi` error mapping, and `just test interop --all` before `lite-07` freezes (plus Option 1's model changes for 2a).
- **Worst cases**:
  - **Flapping claims / redirect loops**: a flapping worker + holder or buggy claim can emit `MOVED` indefinitely; every re-resolving hop or requester MUST enforce a small retry cap and total deadline.
  - **Herd of held requests**: safe under holder-side pacing (`RELEASED` per interval), since the holder decides how many requests to release at once.
  - **Stale or partitioned claims**: if the requester's relay still routes to the holder when `MOVED` lands (worker's `ANNOUNCE_START` has not arrived yet), immediate retry bounces back to the holder unless the requester waits for a route change (`Watch`/`Follow`) or backs off.
  - **Full worker refusing at once**: worker refuses with its own terminal error (no-capacity), not `MOVED`, so the requester stops instead of looping.
  - **Bounded total wait**: bounded by retry cap + requester deadline; holder timer resets on re-hold if a worker withdrew before retry arrived.
  - **Duplicated instances**: none in 2b (the holder never started work and fully closed the first stream before the second starts); possible in 2a if `MOVED` races a worker answer.
  - **Cache and identity splicing**: none in 2b (only honored before `TRACK_INFO` / first group; each retry gets a fresh `broadcast::Consumer`); same risks as Option 1 in 2a.
  - **`moq-transport` compatibility**: `moq-transport` `REQUEST_ERROR` (`rs/moq-net/src/ietf/error.rs:246-324`) has no `MOVED` code; it collapses to `INTERNAL_ERROR` or `DOES_NOT_EXIST`, losing the redirect across IETF hops.

#### Option 3: Path-level read API in `moq-net` and `@moq/net` (no wire change, size `[M]`)

Keep `moq-lite-07` unchanged. Add a path-level read/open helper in `moq-net` (and later `@moq/net`, after [js-claim-refused-exact-route](/quest/m3/js-claim-refused-exact-route.md) lands) that resolves a path, opens its track(s), and if a claim refuses `Unroutable` before any track answers (or before any group arrives), waits for the route table to move (reusing `origin::Consumer::follow` / `Following`, `rs/moq-net/src/model/origin.rs:8478`, `rs/moq-net/src/model/follow.rs:93`, `161`, `191`) and re-requests up to a bounded retry count and caller deadline.

- **Wire and draft impact**: none. Preserves lite-07's freeze schedule, immutable `broadcast::Info::identity`, 0-RTT `TRACK`+`SUBSCRIBE` pipelining, and Resolution rule 2.
- **Rust, JS, and interop work**:
  - Additive public API in `rs/moq-net` (post-`0.22.0` in `m3`) and mirrored in `js/net` (after `js-claim-refused-exact-route.md`).
  - Design care required (`AGENTS.md`: a bad API shape costs a breaking change in every language): a single-track `subscribe_path(path, track)` helper does not cover multi-track broadcast opens (such as catalog + audio + video, or concurrent `text`/`json`/`status` tracks on one broadcast), so the shape would need to wrap opening a broadcast's initial track(s) or build on `Following`.
  - No wire interop changes; `moq-ffi` only if binding users need it.
- **Worst cases**:
  - **Flapping claims**: bounded by the helper's retry count and total deadline; each attempt waits on a route change rather than spinning.
  - **Herd of held requests**: safe; holder-side pacing stays intact.
  - **Stale or partitioned claims**: if the holder's `Unroutable` beats the worker's `ANNOUNCE_START` to the requester, waiting on `Following` / `Watch` avoids spinning against the holder, but a genuine permanent `Unroutable` from a still-announced holder would wait until the caller's deadline unless the path goes offline.
  - **Full worker refusing at once**: worker refuses with a non-`Unroutable` application error, so the helper surfaces it immediately without retrying.
  - **Bounded total wait**: cleanly enforced by one caller deadline across all attempts.
  - **Duplicated instances**: none; the first request is refused before the second is issued.
  - **Cache and identity splicing**: none; every `broadcast::Consumer` stays single-identity and immutable, and retries stop once any track answers or delivers a group.
  - **`moq-transport` compatibility**: over an IETF hop, `Error::Unroutable` maps to `DOES_NOT_EXIST` (`rs/moq-net/src/ietf/error.rs:269-271`) and decodes back as `StreamError::NotFound` (`rs/moq-net/src/ietf/error.rs:315`), so `Unroutable`-triggered retry does not survive a `moq-transport` hop (matching `AGENTS.md`: `moq-lite` takes priority over IETF compatibility).
  - **Scope fit (`AGENTS.md`)**: demand-holding coordinators are currently a `kixel.ai` pattern rather than something a live-media platform needs today, though on-demand transcoders or `#10443` exact-route jobs could hit a similar first-track handoff.

#### Option 4: Status quo (no wire change, no `moq-net` API change, size `[XS]` to close)

Keep `moq-lite-07` and `moq-net`'s public API as they stand after [moq-dev/moq#10450](https://github.com/moq-dev/moq/pull/10450) (while still landing already-planned [js-claim-refused-exact-route](/quest/m3/js-claim-refused-exact-route.md) for JS parity). Applications using demand-holding claims re-request on `Unroutable` before their first group in their own helper, using `origin::Consumer::request` / `origin::Consumer::follow` and their own retry/deadline bounds.

- **Wire and draft impact**: none.
- **Rust, JS, and interop work**: none beyond [js-claim-refused-exact-route](/quest/m3/js-claim-refused-exact-route.md).
- **Worst cases**:
  - Same wire-level behavior as Option 3: 1 extra end-to-end RTT on handoff, holder-side pacing works naturally, zero cache/identity splicing, zero duplicate starts, caller-owned total wait bound, and `Unroutable` still collapses to `NotFound` across `moq-transport` hops.
  - Tradeoff vs Option 3: every application that uses demand-holding claims must write (and not get wrong) its own retry-on-`Unroutable` + route-change-wait + deadline helper, and direct `Consumer::request` + `track.subscribe` callers do not move automatically.

### Recommendation

Recommend **Option 4 (Status quo)** now:

1. **Option 1's worst cases are severe for the exact use case that motivated it.** Relay-side re-resolution bypasses holder-side batch pacing, slamming a newly claiming worker with every held request at once and turning capacity overflow into terminal refusals under Resolution rule 2. It also gives up 0-RTT `TRACK`+`SUBSCRIBE` pipelining on unpinned claims, breaks `broadcast::Info::identity` immutability for multi-track broadcasts, and adds substantial Rust/JS/FFI/draft/proof scope right before `lite-07` freezes.
2. **Option 2b is the cleanest wire change if one is ever wanted**, because it preserves pacing, `TRACK_INFO`, pipelining, and single-identity broadcasts, while disambiguating handoff from absence. Even so, it weakens lite-07's deliberate "every refusal is terminal" rule (`drafts/draft-lcurley-moq-lite.md:402`, `1115`) for one downstream consumer.
3. **Option 4 beats Option 3 for now on API discipline and scope.** `AGENTS.md` keeps non-media mesh/coordinator machinery in `kixel.ai` unless a live-media platform needs it, and `origin::Consumer::follow` already exposes event-driven route changes without polling. Keeping the helper in `kixel.ai` lets real multi-track usage (such as opening `text`/`json`/`status` or catalog + media) mature first, and remains completely reversible: Option 3 can land later in any additive patch release without a wire break.

## Waiting

- Maintainer: Across relays, a request held unanswered by a high-cost prefix claim (`Holder`) stays pinned to that claim's `Identity` and `Node` on `TRACK`/`SUBSCRIBE`, so a cheaper worker claiming the same prefix cannot take it over in flight without the holder refusing `Unroutable` (propagated by [moq-dev/moq#10450](https://github.com/moq-dev/moq/pull/10450)) and the requester issuing a second request. Because Options 1 and 2 change `moq-lite-07-wip` before `lite-07` freezes, which approach should `moq` take?
  - Status quo: no wire or `moq-net` API change; keep `#10450` + [js-claim-refused-exact-route](/quest/m3/js-claim-refused-exact-route.md) and let demand-holding readers retry on `Unroutable` before their first group (Recommended) - preserves lite-07 freeze, holder-side pacing, 0-RTT pipelining, immutable `broadcast::Info::identity`, and terminal refusals; stays reversible for an additive API later
  - Path-level read API in `moq-net` and `@moq/net` (no wire change, move quest to `m3`) - centralizes bounded retry + route-change waiting upstream without touching the wire, at the cost of designing and maintaining a cross-language API shape for a single non-media consumer today
  - Explicit `MOVED` (`0x3C`) stream error code on `moq-lite-07-wip` (requester re-resolves; stays in `m2` gating `lite-07`) - keeps `TRACK_INFO`, 0-RTT pipelining, and holder pacing while disambiguating handoff from genuine `UNROUTABLE`, at the cost of weakening Resolution rule 2's terminal-refusal invariant before freeze
  - Unpinned `TRACK` re-resolved while unanswered with answering `Identity` in `TRACK_INFO` on `moq-lite-07-wip` (stays in `m2` gating `lite-07`) - moves requests transparently at the nearest relay without a second end-to-end RTT, at the cost of losing holder pacing (thundering herd -> terminal worker refusals), breaking 0-RTT `SUBSCRIBE` pipelining and immutable `broadcast::Info::identity`, and heavy Rust/JS/draft/proof churn before freeze

## Related

- [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) - freezes `moq-lite-07`; Options 1 and 2 would gate this
- [A JS track refused through a claim route stops waiting once the exact route wins its path](/quest/m3/js-claim-refused-exact-route.md) - JS parity for `Front::claim_lost` and `Horizon::default()` from `#10450`
