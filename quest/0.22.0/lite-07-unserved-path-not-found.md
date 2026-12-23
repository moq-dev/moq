# [M] Answer NOT_FOUND for an unserved path under a covering claim on lite-07

## Goal

On `moq-lite-07`, when a publisher owns the covering claim or exact route for a requested path and nothing there serves that path (such as requesting `cam.hang/transcode.hang` when only `cam.hang` is published), the publisher answers `NOT_FOUND` (terminal, ending the reader promptly across 1 or more relays), while relays without a route and paths served under another identity continue answering `UNROUTABLE`. Both `rs/moq-net` and `js/net` implement the same contract, and `drafts/draft-lcurley-moq-lite.md` states it explicitly.

Non-goals: adding timers or timeouts, adding new wire error codes, or changing `Front::refuse` to refuse every `UNROUTABLE` request that has not delivered yet.

## Plan

Imported 2026-12-22 from [#13194](https://github.com/moq-dev/moq/issues/13194).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13194](https://github.com/moq-dev/moq/issues/13194)): ✅ have the publisher that owns the covering claim answer `NOT_FOUND` when nothing serves the requested path (defined in draft as "group, track, or broadcast absent", already final in `Error::retry`), while relays without a route and paths served under another identity keep sending `UNROUTABLE`, clarifying the draft and updating both Rust `moq-net` and JS `@moq/net` in the same PR (rejected: refusing every request that never delivered, which breaks `a_stale_route_refusing_a_track_ends_no_reader` and `a_minted_claim_strands_and_asks_again_on_unroutable`; closing [#13194](https://github.com/moq-dev/moq/issues/13194)).

Verified locations on `origin/main` (`792f1317d2`):

- `drafts/draft-lcurley-moq-lite.md`:
  - Line 186: `0x33` `NOT_FOUND`: "Requested group, track, or broadcast absent."
  - Line 189: `0x36` `UNROUTABLE`: "No route to broadcast, or upstream serving session ended."
  - Line 216: Subscribe refusals (missing track, ended broadcast, unserved claim) MUST promptly reset the stream with a typed code.
  - Line 237: `TRACKS` already specifies "Publishers MUST reset with `NOT_FOUND` if the matching claim is a shorter prefix (claims assert capability, not inventory)."
  - Lines 368 and 392: relay forwarding without a covering claim and requests pinned to a claim's `(Identity, Minted)` at a path now served under a different concrete identity reset with `UNROUTABLE`.
- `rs/moq-net/src/error.rs:507-524`: `Error::retry` already maps `StreamError::Unroutable` to `Retry::Reroute` and `StreamError::NotFound` to `Retry::Never` (final).
- `rs/moq-net/src/model/front.rs:1037-1096`: `Front::refuse` strands on `Unroutable` for a received claim (required by `a_stale_route_refusing_a_track_ends_no_reader` in `rs/moq-net/tests/integration/route_failover.rs:761` and `a_minted_claim_strands_and_asks_again_on_unroutable` in `rs/moq-net/src/model/front/tests.rs:1491`), and propagates `NotFound` immediately as a terminal refusal.
- `rs/moq-net/src/model/origin.rs`:
  - `RouteEntry::serves` (lines 2029-2031): `self.server.is_some() || (self.source.is_some() && self.prefix == *path)`.
  - `Routes::best_route` (lines 9365-9382): `(self.best_at_root(path, own, visible)).filter(|entry| entry.serves(path))` filters out a covering exact route (`entry.prefix != *path`) as if no route existed.
  - `Consumer::lookup_inner` (lines 12650-12686): returns `Lookup::failed(Error::Stream(StreamError::Unroutable))` both when no route covers `path` and when a covering local exact route does not serve `path`.
  - `rs/moq-net/src/lite/publisher.rs:199-244` (`poll_node_filter`) and `:1965-1988` (`RequestState::Resolve`): forwards `NodeFilter::Own` when the publisher owns the covering claim and turns `lookup` failure directly into the stream reset code.
- `js/net/src/origin.ts` and `js/net/src/lite/publisher.ts`:
  - `OriginState.best` (`js/net/src/origin.ts:959-962`): returns `undefined` when `row?.exact && row.prefix !== path`.
  - `Consumer.#demand` (`js/net/src/origin.ts:3986-4020`): returns `undefined` (which `js/net/src/lite/publisher.ts:1407,1745,3204,3279,3420` maps to `NotFound`) when `!server` and no other identity serves `path`, even when the peer holds no covering claim at all.
  - `js/net/src/error.ts:530`: `retry` already maps `StreamCode.Unroutable` to `Retry.Reroute` and `StreamCode.NotFound` to `Retry.Never`.

Implementation steps:

1. **Clarify `drafts/draft-lcurley-moq-lite.md`**:
   - Explicitly specify that a publisher owning the covering claim or exact-path announcement resets `TRACK`, `SUBSCRIBE`, `TRACKS`, and `DATAGRAMS` with `NOT_FOUND` when nothing serves the requested path (e.g. a nested path beneath an exact broadcast route, or an unserved path under a claim), while:
     - a relay holding no covering route for the requested path or `(Node, Identity)` resets with `UNROUTABLE`;
     - a publisher whose covering claim's `(Identity, Minted)` is requested for a path now served under a different identity keeps resetting with `UNROUTABLE` so the requester resolves the path anew.
2. **Update Rust `rs/moq-net`**:
   - Distinguish the three cases in `origin` / `lite/publisher`:
     1. The publisher owns the covering route/claim for the requested `(path, identity)` (including exact-path local broadcast routes where `entry.prefix != *path` so `entry.serves(path)` is false) and nothing else serves `path` under another identity -> answer `StreamError::NotFound`. An application claim (`entry.server` set) may serve any path beneath it on demand, so keep dispatching the request to its handler and never answer before it does (`served_route_materializes_on_demand`).
     2. Another identity serves `path` (e.g. a concrete broadcast route took the path under a different identity, or a pin names an identity with no route of its own there) -> keep answering `StreamError::Unroutable`. A pin whose identity still has a route keeps resolving through it even when another claim ranks higher (`a_pinned_request_resolves_its_identity_under_a_better_claim`).
     3. A relay or publisher holds no covering route for `path` (or `poll_node_filter` rejects an unknown/missing node or claim) -> keep answering `StreamError::Unroutable`.
   - Confirm `TRACK`, `SUBSCRIBE`, `TRACKS`, and `DATAGRAMS` all return `NOT_FOUND` in case (1) and `UNROUTABLE` in cases (2) and (3), and check that `Front::refuse` propagates `NOT_FOUND` cleanly across 1-hop and 2-hop relays without stranding.
   - Check existing `rs/moq-net/src/model/origin/tests.rs` assertions for exact-route nested misses and update only those whose contract intentionally changes from `Unroutable` to `NotFound`.
3. **Mirror in JS `js/net`**:
   - Align `js/net/src/origin.ts` (`#demand` / `best` / `#winner`) and `js/net/src/lite/publisher.ts` with the exact same three-way distinction: return `NotFound` when the publisher owns a covering claim/exact route that does not serve the requested path, and `Unroutable` when no covering route exists or when another identity serves the path.
   - Ensure `js/net/src/resume.ts` / `Front` propagates `NotFound` terminally and keeps stranding/re-routing on `Unroutable`.

Verification:

- Add integration tests in Rust (and matching tests in `js/net`) for an unserved nested path (e.g. `cam.hang/transcode.hang` with only `cam.hang` published) through 1 relay and through 2 relays, verifying prompt `NOT_FOUND` termination on `TRACK` / `SUBSCRIBE` / `TRACKS` / `DATAGRAMS`, plus regression cases confirming a relay with no covering route and a path served under another identity still answer `UNROUTABLE`.
- Run all of `rs/moq-net/tests/integration/route_failover.rs` (including `a_stale_route_refusing_a_track_ends_no_reader`) and `rs/moq-net/src/model/front/tests.rs` (including `a_minted_claim_strands_and_asks_again_on_unroutable`).
- Run `just test interop --all` (required by `AGENTS.md` for wire changes across Rust and JS).
- Once [moq-dev/moq#13183](https://github.com/moq-dev/moq/pull/13183) merges, verify the lite-07 case of `nested_end` in `rs/moq-cli/src/integration/identities.rs` (`a_nested_end_under_its_source_is_clean_on_lite07`) ends promptly without waiting out the follow timeout, and update its doc comment if stale.

Public API: none (error code distinction uses existing `StreamError::NotFound` / `StreamCode.NotFound`). Wire: clarifies lite-07 (`draft-lcurley-moq-lite.md`) refusal code (`NOT_FOUND` vs `UNROUTABLE`) for unserved paths under a publisher's covering claim; no new error codes or message formats.

## Closes

- [#13194](https://github.com/moq-dev/moq/issues/13194)

## Related

- [moq-dev/moq#13183](https://github.com/moq-dev/moq/pull/13183) - adds `nested_end` (`a_nested_end_under_its_source_is_clean_on_lite07`) in `rs/moq-cli/src/integration/identities.rs`; verify it ends without waiting once merged
