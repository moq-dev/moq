# [M] A track refused through a claim route moves to the exact route once it is announced

## Goal

A track request that a peer refuses `Unroutable` through a lite-07 claim route
covering the track's path is asked again through the exact route for that
path as soon as the exact route's announcement arrives, instead of staying on
the claim route, neither failing nor re-asked, until its subscriber gives up.
A refusal from a route that is still the right one stays the track's verdict,
as today.

## Plan

Found 2026-11-29 by kixel-ai/kixel.ai's load tests
([kixel-ai/kixel.ai#387](https://github.com/kixel-ai/kixel.ai/pull/387), quest
`quest/m1/fleet/load-flakes.md` there), at moq `e1034116c9`: a device renewing
its certificate dials its signer, and the signer's acceptor subscribes to the
dialer's `<mesh>/<B>/renew/.client` broadcast. Under load the acceptor's
request sometimes ran before B's `.client` announcement arrived. In two of two
traced failures, at the acceptor A, in the origin front for that path:

1. `Selected { best: route 15 (claim, carried) }`, `Request`, `Resolved Ok(0)`:
   the request resolves through a claim route covering the path, B's node
   route `<mesh>/<B>`, whose identity (`f986a6…`) is not the `.client` route's.
2. `Wanted`, then `Query { track, source 0 }` sends `Subscribe` and
   `TrackInfo` to B naming that identity.
3. B's lite publisher answers `unroutable`: B has no route with that identity
   at that path (its `.client` route is `23f9bc…`), so the refusal is right.
4. B's `.client` announcement then reaches A (`subscriber::routed: announce
   route=…/renew/.client`), after which A's front logs `Selected { best: route
   15 }` again with no action, and `TrackInfo { result:
   Err(Stream(Unroutable)), retry: None } actions=[]`; in one trace a second
   `Query` went through the same route with the same identity.
5. The subscription never resolves or fails until the subscriber gives up 5 s
   later.

So the front has the machinery, a track stranded by an unroutable answer from a
received route waits for the table to move (`strands`, `track.stranded` in
`rs/moq-net/src/model/front.rs`), but in this sequence the table's move did not
change the front's selection: the claim route stayed `best` for a path the
exact route now announces. Start there: find why `<mesh>/<B>/renew/.client`'s
announcement does not win selection over the `<mesh>/<B>` claim (claim ranking,
the exact route being announced hidden, or the front not re-selecting on that
change), and fix the selection or the wake, not with a timed retry, which
moq-dev/moq#7836's decision 2 rules out.

Reproduce it first in a test: a research pass on `450b06c47` could not with six
probes over in-memory lite-07 sessions, since there the covering route was a
plain broadcast, not a claim, so asking through it parked rather than being
refused, and `Following` moved to the exact route on its announcement (a
`Restart`). kixel's own simulation, with an in-memory `moq_relay::cluster::Cluster`
and `follow(path, None)`, parked on the covering route and never saw the
`unroutable` for the same reason. A reproduction needs a claim route carried
over a lite-07 session (as `moq_relay::cluster::Cluster` forms between nodes),
a request through it that the far side refuses by identity, and then the exact
route's announcement.

kixel no longer works around this: kixel-ai/kixel.ai#387 removed its pin of the
dialer's route identity (which changed kixel's session-id wire format and let a
forged dial stay pending), so kixel's renewal test fails under load until this
lands and kixel bumps moq.

Decided 2026-11-29 (maintainer, kixel's `/quest-run`): ✅ fix this in moq and
drop kixel's identity pin (rejected: keeping the pin in kixel; capping forged
dials around it). ✅ A sibling of
[follow-refused-retry](/quest/m3/follow-refused-retry.md), not an edit to it:
that quest re-asks a refused `Following` after an identical handler swap, while
this is a front's track request staying on a covering claim after a more
specific route arrives; the same path-scoped wake may serve both.

Public API: none expected. Wire: none expected.

## Related

- [A refused follower asks a replacement handler](/quest/m3/follow-refused-retry.md) - the same family: a refusal not re-asked when the route changes
- [A route change writes once and wakes only the fronts it affects](/quest/m3/route-wakes.md) - changes which fronts a route change wakes
