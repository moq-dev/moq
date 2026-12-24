# [S] kuic has every quinn fix it needs

## Goal

kuic, kuic-sock's `udp`, moq-tokio's `quic::driver`, and kongest's
Cubic and BBR3 carry every security and correctness fix quinn has landed since
the last sync, each ported with its regression test or recorded as not
applying. The fork ledger in `rs/kuic/README.md` says how far upstream was
checked.

## Plan

Recurring child of the [vendor sync](/quest/0.24/vendor-sync/README.md), which
says how each run works and recurs. Decided 2026-10-27 (maintainer): the hard
fork never merges upstream, so checking upstream is recurring work.
Decided 2026-11-18 (maintainer, /quest-plan): compatibility with quinn's API
is not a goal, so kuic's API changes freely, and a fix is ported to the fork's
shape.

Last checked 2026-12-13 ([moq-dev/moq#11594](https://github.com/moq-dev/moq/pull/11594)):
quinn `main` through
[`d20d5fbe`](https://github.com/quinn-rs/quinn/commit/d20d5fbe3b335d77533d07fc5aa62fba0369c62d),
`0.11.x` through `71e4f567`,
[quinn#2481](https://github.com/quinn-rs/quinn/pull/2481)'s BBR3 at
[`0ebaf7e2`](https://github.com/quinn-rs/quinn/pull/2481/commits/0ebaf7e2c9932e432ef5e7caf916291b02d8277e),
and the BBR3 reference heads (Google's Linux BBRv3, draft-ietf-ccwg-bbr, and
QUICHE's BBR3), all recorded in `rs/kuic/README.md`'s `Upstream` section with
every disposition. Start there, recheck the BBR3 references with quinn#2481,
and record the new heads and any divergence in the same place. Also diff the
still-open [quinn#2942](https://github.com/quinn-rs/quinn/pull/2942) (chunked
`SentPackets`), which kuic ported as `connection::slots` without recording a
head; it stood at `711a7b96` on 2026-12-16. Record its checked head next to
quinn#2481.

Learned: a fix missing from the ledger is often already held, since the fork
reworked the same code, so check the fork's code before porting. A fix to
quinn's `Endpoint::client` or `server` lands in `kuic_sock::bind`, which the
driver's test helpers bind through, and a congestion or pacer fix in
`rs/kongest`, while the ledger stays in kuic's README. Most of `0.11.x`
backports `main`; compare its commits by subject.

Ruled out: quinn's batched `read_datagrams`
([`2697de1e`](https://github.com/quinn-rs/quinn/commit/2697de1e1314cb9f98502b7323acd5bdd836b582))
waits on [slab-pooled zero-copy kuic](/quest/0.24/relay-fast-path/quic-engine.md).

Public API: none expected; a ported fix that changes one says so. Wire: QUIC
behavior follows upstream's fixes.

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - run once per release cycle

## Related

- [Dependency audit](/quest/0.24/audit-deps.md) - lists quinn's RustSec and GHSA advisories each run
