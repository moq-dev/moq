# [S] Retry a refused subscribed group read in js-net when its route recovers

## Goal

A subscribed group read in `@moq/net` whose recovery fetch is refused with `UNROUTABLE` (or another retryable error while the route still serves) asks the same route again once the route table moves, without charging `UNROUTABLE` refusals against the two-attempt cap in `Attempts`.

Non-goals: Rust changes (handled in [moq-dev/moq#13185](https://github.com/moq-dev/moq/pull/13185)), public API or wire changes, and timers or polling loops.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` on [moq-dev/moq#13218](https://github.com/moq-dev/moq/issues/13218)): ✅ plan an `[S]` quest in `0.22.0` waiting on Rust PR [moq-dev/moq#13185](https://github.com/moq-dev/moq/pull/13185) (whose retry accounting is still `AFK (unsure)`), adding a route news signal that `#replace` waits on and not charging `UNROUTABLE` refusals in `Attempts.take` (rejected: starting without waiting on `#13185`; closing `#13218`).

### Root cause on `origin/main`

1. In `js/net/src/resume.ts`, when a subscribed group resets with a delivery loss (`EVICTED`, `TOO_FAR_BEHIND`, `DELIVERY_TIMEOUT`) while its track subscription stays alive, `#replace` (`js/net/src/resume.ts:4045,4152-4191`) asks the serving route's `fetchGroup` (`:4152`) for the remaining frames.
2. If that route temporarily has no upstream of its own and refuses with `StreamCode.Unroutable`, `fetch.generation === generation` keeps `#replace` from issuing another request (`:4154`).
3. When the route table later moves while the same route still wins, `Route.moved()` (`js/net/src/resume.ts:492-494`) only sets `this.#moved = true` without waking `#replace` or advancing a signal, and `this.generation` does not change. Only a read that also lost its subscription is stranded for `#unstrand`, so the subscribed group read waits forever even though a fetched read of the same group retries and finishes.
4. `Attempts.take` (`js/net/src/resume.ts:186-198`) charges every attempt against the 2-attempt cap regardless of whether a refusal was `UNROUTABLE`.

### Approach

- Mirror the settled Rust refusal and retry-accounting rule from [moq-dev/moq#13185](https://github.com/moq-dev/moq/pull/13185) once it lands.
- Reuse `Front.#moves` (`js/net/src/resume.ts:4367`, already bumped when the route table moves while the same route still wins) by passing its signal into `Route`, rather than maintaining a second movement counter, so `#replace` (`js/net/src/resume.ts:4152-4191`) observes route-table movement and wakes on it.
- Capture the news value before starting the fetch (never after it settles) so a route move arriving while the `fetchGroup` request is in flight cannot cause a missed wakeup.
- Retry on the same route when news has advanced past the snapshot taken for the refused request, without turning non-retryable or terminal errors into retry loops, and without asking a failed copy again.
- Do not charge `StreamCode.Unroutable` refusals against the two-attempt cap in `Attempts.take` (`js/net/src/resume.ts:186-198`), while still enforcing the cap on other retryable errors (confirm exact accounting against merged `#13185`).

### Verification

Add unit tests in `js/net/src/resume.test.ts` (using the `counted` helper) covering:

- A route move arriving after an `UNROUTABLE` refusal retries the subscribed group read and delivers the remaining frames.
- A route move arriving while the `fetchGroup` request is still in flight (before the refusal settles) does not lose the wakeup and still retries.
- Repeated `UNROUTABLE` refusals across moves do not exhaust the attempt limit.
- Another retryable error still hits the attempt limit and fails instead of looping forever.
- A failed copy is not asked again after refusal/failure.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13185](https://github.com/moq-dev/moq/pull/13185) merges to `main` so JS mirrors Rust's settled retry-accounting rule (still marked `AFK (unsure)` on that PR). Check: `gh pr view 13185 -R moq-dev/moq --json state,mergedAt`.

## Closes

- [#13218](https://github.com/moq-dev/moq/issues/13218)

## Related

- [moq-dev/moq#13185](https://github.com/moq-dev/moq/pull/13185) - Rust counterpart fixing the same subscribed-group refusal stall
- [moq-dev/moq#13224](https://github.com/moq-dev/moq/pull/13224) - merged JS resume backfill fix touching `js/net/src/resume.ts`
- [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) - metamorphic cache-transparency oracle and recovery branch reachability
