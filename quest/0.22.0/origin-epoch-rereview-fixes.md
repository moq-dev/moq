# [M] A superseded epoch or colliding claim never answers for the live one (Rust and JS)

## Goal

In `moq-net` and `@moq/net`, a consumer held on an older epoch still loses its
validity when another identity takes the path, a front whose serving source
detached stops admitting fresh requests, a JS publisher's pending wire demand
reselects when a newer claim wins, and lite-07 routes reported on one session
never share a key. Each bug has a regression test. No public API or wire
change.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Found by the retroactive reviews of PRs merged under quest `v0.27.0` to
`v0.29.0` ([moq-dev/moq#9917](https://github.com/moq-dev/moq/pull/9917)), each verified
against main at `c77db46fb6`. The fixing PR lists every originating PR below
under `## Caused by` as `- [moq-dev/moq#N](url) - what it got wrong (found by
reviewer)`, and adds one regression test per bug.

1. **A consumer kept on an older epoch drops out of validity checks.** Since
   `#live` turns down an older-epoch entry (`js/net/src/consume.ts:160`),
   `insert()` overwrites it at the same identity key (`consume.ts:172`) while a
   reader still holds it, and `#check` (`consume.ts:241`) walks only `#cache`;
   `sameIdentity` ignores the epoch (`js/net/src/wire.ts:150`). When another
   identity later takes the path, the held epoch-1 `Validity` never aborts, so
   its path-only lite-07 subscriptions keep answering under the wrong identity
   (`js/net/src/lite/subscriber.ts:1068-1071`). Fix: keep displaced live
   entries visible to `#check` (a per-path set removed when their consumer
   closes, keeping the path in `#paths` until then); test hold epoch 1, insert
   epoch 2, announce identity Y, and assert the held validity aborts.
   Caused by [moq-dev/moq#9575](https://github.com/moq-dev/moq/pull/9575) (found by reviewer)
2. **A front with no serving source still admits fresh requests.** On source
   close the front drops the epoch-2 route (`rs/moq-net/src/model/front.rs:546-564`),
   but `rs/moq-net/src/model/origin.rs:5623-5632` writes `pending.epoch` only
   when a source attaches, so a fresh lookup that still sees the lingering
   epoch-2 claim winning passes the join check (`origin.rs:8627-8633`) and then
   reads epoch 1 once the front fails over. Fix: make the admission a typed
   field (the admitting epoch, or none), cleared when the serving source
   detaches and set from the new source's epoch on attach, and require it in
   the join check.
   Caused by [moq-dev/moq#9575](https://github.com/moq-dev/moq/pull/9575) (found by reviewer)
3. **JS wire demand keeps waiting on a superseded claim.** `#demand` fixes its
   entry once (`js/net/src/origin.ts:2941`) and its inner loop (`origin.ts:2973-3006`)
   wakes only on that entry's server, so when a same-identity epoch-2 claim
   wins, the old handler's answer (`origin.ts:2984`) or refusal (`:2987`) is
   returned, or the wait lasts until the peer cancels. Fix: also wake on route
   table changes and reselect whenever `bestEntry` no longer names the entry or
   a local broadcast wins, before accepting an answer or refusal.
   Caused by [moq-dev/moq#9575](https://github.com/moq-dev/moq/pull/9575) (found by reviewer)
4. **Lite-07 claim keys can merge independent routes.** `keyOf`
   (`js/net/src/connection/forward.ts:32`) joins prefix and identity with NUL
   in a string, a minted identity stringifies to bare text, and neither
   `Path.check` (`js/net/src/path.ts:165`) nor `Identity.parse` rejects NUL, so
   a named and a minted identity with the same text, or a crafted NUL path
   under a shared auth root, share a key: the second route replaces the first
   and withdrawing either removes the other's live route on the client. Fix:
   key by prefix and typed identity separately (a nested map keyed by the
   identity value), and track each interest's reported routes as pairs.
   Caused by [moq-dev/moq#9720](https://github.com/moq-dev/moq/pull/9720) (found by reviewer)

Public API: none. Wire: none.
