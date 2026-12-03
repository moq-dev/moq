# [M] A JS track refused through a claim route stops waiting once the exact route wins its path

## Goal

A `@moq/net` reader whose track a lite-07 claim route covering its path refuses
`Unroutable`, with no group delivered, ends `Unroutable` as soon as another
identity wins the path, as the Rust front now does
(`Front::claim_lost` in `rs/moq-net/src/model/front.rs`), instead of asking the
same claim again until its subscriber gives up. A track that delivered from the
identity, a refusal from a route that is not a claim, and a claim whose identity
still wins the path keep today's behavior, and the slot is never moved onto the
winner's identity.

## Plan

Found reviewing the Rust fix: `Origin.reroute` in `js/net/src/origin.ts` wakes
the attached source's stranded reads (`slot.moved`) whenever the same route
still wins, and `moved()` in `js/net/src/resume.ts` asks that source again, so
the loop the Rust front had remains. Reproduce it first with a claim route
carried over a lite-07 session, a refusal by identity, then the exact route's
announcement, in either order; the Rust integration test
`rs/moq-net/tests/integration/claim_refused_exact_route.rs` is the model. Pass
the path winner's identity into the slot's selection (the Rust `superseded`) and
end the stranded reads the claim refused, in both announcement orders. Judge the
winner over every route the origin holds, not the reader's split horizon or
upstream view, which hide a winner held by the peer that asked, as the Rust
front does since the node-uplinked case in that integration test.

Decided 2026-11-30 (maintainer, [moq-dev/moq#10008](https://github.com/moq-dev/moq/pull/10008#issuecomment-7272393016)):
✅ the Rust front's fix lands first and the JS front follows in this quest, with
its own reproduction (rejected: mirroring JS in that PR).

Public API: none expected. Wire: none.

## Related

- [A route change writes once and wakes only the fronts it affects](/quest/m3/route-wakes.md) - changes which fronts a route change wakes
