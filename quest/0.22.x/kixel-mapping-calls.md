# [M] Map tunnels, flows, and pushes onto another path

## Goal

A client can give another name to something that accepts tunnels or datagram flows, or that listens for pushes, as [a mapping](/quest/0.22.x/kixel-mappings.md) does for a broadcast. With `studio/switcher` mapped onto `studio-7/switcher`, a dial to `studio/switcher` reaches whoever accepts at `studio-7/switcher`. Relays do the work, and the client that declares the mapping carries none of the bytes.

- **Each kind is asked for by name.** Mapping the broadcasts beneath a prefix never maps the tunnels, flows, or pushes there. Someone who shares the cameras beneath a prefix does not also share what controls them.
- **The acceptor learns who really dials**, not who declared the mapping, and a listener who really pushes.
- The rest is as for a broadcast: a real claim at the same prefix wins, a mapping is followed once, and it lasts as long as whoever declares it.

Non-goals: listing what accepts or listens behind a mapping, and [splicing a broadcast into a push](/quest/0.22.x/kixel-splice-and-tee.md).

## Plan

Decided 2026-12-26 (maintainer):

- ✅ Tunnels and pushes can be mapped as broadcasts can.
- ✅ A mapping says which kinds it is for (rejected: one mapping carrying everything beneath a prefix that its declarer has rights to).

A claim already belongs to one service, so a target on a claim of `Stream`, `Datagram`, or `MoqPush` (`rs/kixel-net/src/link/service.rs`) names its kind with nothing more on the wire.

Recommended shape, which the implementer may change:

- **Rights.** What the declarer would need to pass the bytes on itself: `Accept` on the new path and `Dial` on the whole target for tunnels and flows, `Listen` and `Push` for pushes. Check them again whenever a grant narrows, as for a broadcast.
- **Resolve where the dial enters, after naming the dialer.** The first relay checks the grant and sets `Metadata` by the path the dialer named, since its grant covers that one, and only then swaps the path. Later relays see an ordinary `DIAL` or `PUBLISH` for the target.
- **The acceptor sees its own path.** The bytes inside may still name the path the dialer wrote, as an HTTP request does, and no relay edits them. Document that an acceptor goes by the tunnel's path.
- **When a mapping ends**, reset the tunnels, flows, and pushes open through it, as when a grant no longer covers their path. Those opened at the target itself go on.
- **Retries.** A dial refused `NO_CAPACITY` tries the target's other claims, never the mapping's.
- Update "Routing a Tunnel", "Metadata", "Grants for Tunnels", and "MoQ Push" in `drafts/draft-lcurley-kixel.md`, and `doc/bin/relay/cluster.md`.

Tests, for each of the three kinds:

- A dial to the new name across three relays reaches the target's acceptor, with the dialer's own metadata and the target's path, and nothing crosses the declarer's link.
- A dialer with a grant on the new name alone, and one with a grant on neither.
- A mapping of the broadcasts at a prefix leaves a dial there `UNROUTABLE`.
- A declarer without `Accept` on the new name, or without `Dial` on all of the target, maps nothing. Narrowing either, withdrawing, and disconnecting each reset what is open through the mapping and nothing else.
- An acceptor that appears at the new name takes the next dial, and hands it back when it leaves.

Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: the mapping handle for tunnels, flows, and pushes, behind `_kixel`. Wire: none beyond the mapping's own target, allowed on three more services.

## Required

- [Tell a push listener who is publishing](/quest/0.22.x/kixel-push-metadata.md) - the metadata a mapped push carries to its listener
- [Map one path onto another in the relays](/quest/0.22.x/kixel-mappings.md) - the target on a claim, and whether a grant on the new name is enough
