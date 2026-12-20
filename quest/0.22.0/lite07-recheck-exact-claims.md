# [S] Re-evaluate lite-07 told exact claims when same-identity origin routes change

## Goal

Re-evaluate a lite-07 publisher answer's told exact claims across Rust (`moq-net`) and JS (`@moq/net`) whenever the origin's routes for that broadcast identity change (arrival, departure, or `Above` status change), with regression tests covering all three cases once PR #12410 lands.

Non-goals: changing the lite-07 wire format or adding exact-path semantics to `Prefixes`.

## Plan

Context: found during review of [moq-dev/moq#12410](https://github.com/moq-dev/moq/pull/12410). A lite-07 publisher answer (`Answer::sync` in `rs/moq-net/src/lite/publisher/routed.rs`) checks `Consumer::serves(path, identity)` only when the route node reports a change for that `(path, identity)` key or on a grant change. Because whether an exact-handle claim is served also depends on the origin's other routes of that identity, a told verdict can go stale when:
1. a second copy of the identity arrives at or departs from a covering path (e.g. an `alone` filing at `P` from an exact handle beside a covering copy at `Q`: withdrawing `Q` leaves the peer told `P`);
2. a same-identity `Above` status change alters what an exact filing serves;
3. a filing is judged before the origin holds it (`serves` treats an unheld identity as served).

Steps:
- In Rust `rs/moq-net/src/lite/publisher/routed.rs`, index told exact claims by identity and re-run `sync` for an identity's told keys whenever the origin's routes of that identity change (or carry the verdict on the node's claim so changes arrive on that key directly).
- Audit and update JS `js/net/src/lite/answer.ts` (`origin.shows`) for the same stale-verdict cases so Rust and JS stay in parity.
- Add regression tests in both Rust (`rs/moq-net`) and JS (`js/net`) covering all three transitions (covering copy arrival/departure, `Above` status change, and filing judged before the origin holds it).
- Verify with `just test rs`, `just test js`, and `just ci`.

Public API: none (behavior fix). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#12410](https://github.com/moq-dev/moq/pull/12410) lands `scope_exact` and `mount_exact` on `Origin`; check the PR is merged.

## Closes

- [#12447](https://github.com/moq-dev/moq/issues/12447)
