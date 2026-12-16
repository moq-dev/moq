# [S] Scope kixel-net claim withdrawal to copies of the ended filing

## Goal

Ending or taking over an upper-path claim in `kixel-net` (`rs/kixel-net/src/route/relay.rs`) withdraws only copies derived from that filing and preserves independent deeper-path filings of the same identity on `moq-lite-07` (covering both explicit end and takeover by another identity or broadcast). This lets [moq-dev/moq#11329](https://github.com/moq-dev/moq/pull/11329) drop its `OwnClaims` `Change::Lost` workaround.

Non-goals: changing `moq-lite-07` wire messages, altering `OwnClaims` end-vs-lost semantics, or changing cross-identity dominance rules.

## Plan

Decided 2026-12-14 (maintainer, `/quest-import` of [#11829](https://github.com/moq-dev/moq/issues/11829)): ✅ fix `kixel-net` `withdraw` directly (rejected: keeping or expanding the `OwnClaims` `Change::Lost` workaround in [#11329](https://github.com/moq-dev/moq/pull/11329), which leaves explicit ends broken and adds an 800 ms debounce hold on takeovers).

Guidance:

1. **Root cause in `rs/kixel-net/src/route/relay.rs` (`withdraw` / `Of`)**:
   - Trace why filing the same identity independently at `room` (`above = 0`, depth 1) and `room/a/b` (`above = 0`, depth 3) causes `withdraw` (`rs/kixel-net/src/route/relay.rs`) to drop and hold back `room/a/b` when `room` reports `Change::Ended` (both when `above` is dropped and when another identity/broadcast takes `room`, and across 1-hop, 2-hop, and late-connecting peers).
   - Inspect `withdraw`, `of(claim, origin)`, `given_of(claim)`, and `stale_copy` in `rs/kixel-net/src/route/relay.rs` together with how `Item::above()` / `claim.chain` are set when a claim is forwarded across hops or presented under a scoped origin (`rs/moq-net/src/model/origin.rs`). Ensure an independent filing at `room/a/b` is never matched as a copy of the ended filing at `room` (and check whether `withdrawn` / `self.ended` records are keyed or matched too broadly on `(at, identity)` / `of`).
   - Preserve the existing invariant that genuine downstream/scoped copies of an ended filing (same announcer, shifted `above` matching the presentation depth from the ended filing's base) ARE still withdrawn and held back against stale restatement.
2. **Tests**:
   - Add unit tests in `rs/kixel-net/src/route/` and integration tests in `rs/moq-net/src/model/origin/tests.rs` (plus lite-07 session tests) reproducing both cases from [#11829](https://github.com/moq-dev/moq/issues/11829):
     - Two handles on one origin scoped to `room` and `room/a/b` claiming `""` with the same `Identity`:
       - Case 1 (`drop(above)`): lite-07 peers 1 hop away, 2 hops away, and connecting afterwards still list and can subscribe to `room/a/b`.
       - Case 2 (another identity claims or routes `room`): lite-07 peers still list `room` and `room/a/b` before and after the takeover (including late-connecting peers).
     - Negative/regression check: an actual scoped copy derived from the `room` filing (not an independent filing at `room/a/b`) is still withdrawn and held back when `room` ends.
3. **Follow-through**:
   - If [moq-dev/moq#11329](https://github.com/moq-dev/moq/pull/11329) is still open when this lands, note that its `OwnClaims` `Change::Lost` workaround can be removed cleanly (or remove it directly if already merged).

Public API: none. Wire: none.

## Closes

- [#11829](https://github.com/moq-dev/moq/issues/11829)

## Related

- [Add local exact-path mount_exact and scope_exact on moq-net Origin](/quest/0.22.x/origin-exact-scope-mount.md) - PR [#11329](https://github.com/moq-dev/moq/pull/11329) hit Case 2 and carried the temporary `OwnClaims` workaround
