# [M] A track refused through a claim route stops waiting once the exact route wins its path

## Goal

A track that a peer refuses `Unroutable` through a lite-07 claim route covering
its path stops waiting as soon as the exact route's announcement makes another
identity win the path: it ends `Unroutable`, so its requester resolves the
winner on a fresh front, as every new request at the path already does.
Today it stays stranded on the claim's front, neither failing nor re-asked,
until its subscriber gives up. A refusal from a route whose identity still
wins the path is handled as today, and the front keeps serving its other
tracks on its own identity.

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

Why the claim stayed `best`, from `main` at `5218ba50f`: the front resolved
through the claim, so it took the claim's identity (`f986a6…`), and `pick` in
`rs/moq-net/src/model/origin.rs` ranks only routes of a resolved front's own
identity. The exact route (`23f9bc…`) is never a candidate for that front; a
claim does not outrank it, since `RouteTable::best_route` ranks the most
specific tier first and a fresh front at the path picks it. That stickiness is
decided: a front whose identity another broadcast replaced stays on its own
identity's routes for its subscribers and never splices onto another
(maintainer, 2026-10-08, in [route-wakes](/quest/m3/route-wakes.md)); new
requests take a fresh front on the winner. The gap is the stranded track
(`strands`, `track.stranded` in `rs/moq-net/src/model/front.rs`): on the table
moving, `Front::selected` finds its serving route still best and `unstrand`
asks the same source again (the trace's second `Query`), which refuses again,
and no route of that identity will ever serve the path.

Recommended fix: `select` in `origin.rs` already reads the path's winner for
the front's pending request; tell the machine whether the front's identity
still wins its path (a field on `Event::Selected`, say), and have a front
whose identity has lost the path end its stranded tracks with their refusal
instead of asking again, leaving its spliced tracks alone. Not a timed retry,
which moq-dev/moq#7836's decision 2 rules out. The reproduction should also
confirm B's refusal is right: if a request naming the claim's identity at a
path that claim covers should be answered there, the fault is B's and the
front is right to wait.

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

kixel stops working around this: kixel-ai/kixel.ai#387 removes its pin of the
dialer's route identity (which changed kixel's session-id wire format and let a
forged dial stay pending), so kixel's renewal test fails under load until this
lands, kixel bumps moq, and its acceptor re-requests (or follows) the path
after the track's `Unroutable`.

Decided 2026-11-29 (maintainer, kixel's `/quest-run`): ✅ fix this in moq and
drop kixel's identity pin (rejected: keeping the pin in kixel; capping forged
dials around it). ✅ A sibling of
[follow-refused-retry](/quest/m3/follow-refused-retry.md), not an edit to it:
that quest re-asks a refused `Following` after an identical handler swap, while
this is a front's track request staying on a covering claim after a more
specific route arrives; the same path-scoped wake may serve both.

Decided 2026-11-30 (maintainer, kixel's `/quest-run`): ✅ once another
identity wins the path, a track the front's claim refused `Unroutable` ends
`Unroutable`, so its requester re-requests or follows the path and lands on
the winner's fresh front (rejected: moving the front onto the winner; kixel
announcing `.client` under its node claim's identity, which the draft allows
as "optionally under the claim's Identity" but would tie a dialer's broadcast
to its node's claim). It keeps the 2026-10-08 rule (moq-dev/moq#5010) that a
front never splices onto another identity, which the lite draft makes a MUST
("MUST NOT splice across differing Identities"); the draft also says
refusals "are never retried on sibling claims", so re-asking the same source
(`unstrand`) is the bug; and it matches
[moq-dev/moq#9575](https://github.com/moq-dev/moq/pull/9575), where a
superseded front's refused request fails `UNROUTABLE`. B's refusal is right by
the draft: a non-empty `Identity` pins the stream, `UNROUTABLE` if absent.

Public API: none expected; a stranded track now ends `Unroutable` where it hung.
Wire: none expected.

## Related

- [A refused follower asks a replacement handler](/quest/m3/follow-refused-retry.md) - the same family: a refusal not re-asked when the route changes
- [A route change writes once and wakes only the fronts it affects](/quest/m3/route-wakes.md) - changes which fronts a route change wakes
