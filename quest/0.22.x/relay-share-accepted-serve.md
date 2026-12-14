# [S] Share the accepted-session tail of Serving::start and Admitted::serve

## Goal

`moq-relay` answers and supervises an admitted session through one code path, whether the relay accepted it itself (`Connection`'s `start` in `rs/moq-relay/src/connection.rs`) or an embedder handed it to `Admitted::serve` (`rs/moq-relay/src/cluster.rs`), so the origin clearing, `lease.preparing`, drain count, deadline-bounded SETUP reply, and `supervise` join exist once. Behavior of both paths stays as it is.

## Plan

Raised by the final review round of [moq-dev/moq#10666](https://github.com/moq-dev/moq/pull/10666), which landed `Admitted::serve` as a mirror of `start`: about 45 duplicated lines, including a second copy of the unadmitted-direction origin clearing (`without_publisher`/`without_subscriber`). The maintainer chose to land #10666 duplicated and share the code in this follow-up ([decision](https://github.com/moq-dev/moq/pull/10666#issuecomment-7636838117)).

- Route `Admitted::serve` through the `Incoming` trait (`rs/moq-relay/src/incoming.rs`), using `incoming::Accepted` (today behind `test-support`) as the bare-`Handshake` impl, and factor the post-admission tail of `start` into one helper both callers use.
- Keep the differences explicit, not lost: `serve` also narrows by the handshake's SETUP role (an embedder may call `scope` before reading the SETUP), `start` applies `with_quic_limits` and drives through `R::drive` on its connection's runtime, and the two bound the SETUP reply with `until_deadline` vs a `select!` on `expired`.
- The existing tests on both paths ([moq-dev/moq#10666](https://github.com/moq-dev/moq/pull/10666)'s `tests/integration/peer_link.rs` and its stalled-SETUP and default-origin tests, plus the relay's own accept tests) keep passing, and the default-origin tests still fail with the origin clearing removed from the shared helper.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10666](https://github.com/moq-dev/moq/pull/10666) (`feat/relay-embedding`) merges to `main`. Check with `gh pr view 10666 -R moq-dev/moq --json state` (`MERGED`).

## Related

- [Widen embedded relay sessions on in-band AUTH](/quest/0.22.x/relay-embedder-auth-widen.md) - also changes `Admitted::serve`
