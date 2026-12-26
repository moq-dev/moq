# [L] Map one path onto another in the relays

## Goal

A client says over a `kixel-00-wip` link that a path, or everything beneath a prefix, is read from somewhere else: "for `staging/cam`, read `cam`". Readers of `staging/cam` then get the broadcast at `cam`, as if a program republished it, but relays do the work and share one copy with readers of `cam`. The client that declares the mapping carries no media.

- **A real publisher wins.** A claim without a mapping at the same prefix is always followed first. A longer prefix still wins over a shorter one, whichever of them is a mapping.
- **Followed once.** The source of a mapping is never read through another mapping.
- **It lasts as long as whoever declares it.** Once that client leaves, withdraws it, or loses the rights it needs, reads through it end.

Non-goals: tunnels, datagram flows, or pushes through a mapping ([next](/quest/0.22.x/kixel-mapping-calls.md)); publishing through one; listing what lies behind one ([next](/quest/0.22.x/kixel-mapping-listings.md) too); carrying mappings on `moq-lite` or IETF sessions, between relays or from a client.

## Plan

Decided 2026-12-26 (maintainer):

- ✅ Relays resolve a mapping (rejected: a program that subscribes and republishes, which pays for the media twice on its own link).
- ✅ Followed once (rejected: chains, which need loop detection and make it hard to say what a name reads).
- ✅ One broadcast or a whole prefix.

`Producer::mount` and `mount_exact` (`rs/moq-net/src/model/origin/producer.rs`), `Attach::mounts` (`rs/kixel-net/src/link/service.rs`), and `rs/kixel-net/src/link/rooted.rs` do this today for one session: they are fixed when it is admitted, read-only, and never chain. A mapping is the shared, live version.

Recommended shape, which the implementer may change:

- **Wire.** An optional target on the `Claim` of a Route Stream, for the MoQ service alone until [tunnels and pushes](/quest/0.22.x/kixel-mapping-calls.md) take it too: the source path, and whether only that path is meant or everything beneath it. A client sends it to its relay and routing nodes send it to each other. A relay tells any other edge an ordinary claim, so a reader never learns the source's name.
- **Resolve where the request enters.** The first relay whose best claim has a target swaps the path, then resolves the source among claims without a target, before it picks the shared upstream copy (`lookup_inner` in `rs/moq-net/src/model/origin/consumer.rs` already does this for a mount). What it forwards names the source's path, Identity, and Node, so later relays see an ordinary request and never swap again.
- **`kixel-00-wip` only.** A relay never tells a claim with a target over `moq-lite-07` to another relay, and declaring one on a session that cannot carry it fails. Readers on any wire can still read through a mapping their own relay holds, since the relay swaps the path first.
- **Rights.** The relay that takes the claim checks that the client's `Publish` grant covers the new path and its `Subscribe` grant covers the whole source, hidden paths included, or else ignores the claim, as it does any other outside a grant. It checks again whenever either grant narrows and withdraws the mapping if they no longer cover it.
- **Ending reads.** Readers through the mapping share an upstream copy with direct readers, so end each reader by the mapping's validity rather than end the copy. The short grace a claim gets while its publisher reconnects applies here too.
- **Identity.** A read through a mapping stays on one Identity of the source and ends with it, so a restarted source never continues an old timeline.
- **Accounting.** Count egress under the path the reader named, as for a mount. A session's own mounts apply before mappings do.
- **API.** A handle on `origin::Producer` that withdraws the mapping when dropped and never yields requests, beside `mount`. `route::node::Attr` has public fields and is not `#[non_exhaustive]`, so carry the target without breaking it, and check with `just api-diff --deny --changed=origin/main`.
- Specify it in `drafts/draft-lcurley-kixel.md` ("Claims and Routes", "MoQ", and "Security Considerations"), and document it in `doc/concept/identity.md`. If [`@kixel/net`](/quest/0.23/kixel-net/js-kixel-net.md) landed first, add it there in the same PR.

Tests:

- One broadcast and a prefix read across three relays, with the declaring client's link carrying no media, and one upstream copy shared with a direct reader.
- A `moq-lite-07` reader whose relay holds the mapping, and a relay joined over `moq-lite-07` that is told nothing of it.
- A real publisher appearing at the new name takes over followers, and one leaving hands them back.
- A mapping whose source is only another mapping reads nothing, and two that point at each other end at once.
- A client that may not publish the new name, or may not read all of the source, maps nothing. Narrowing either right, withdrawing, and disconnecting each end reads through the mapping and leave direct readers alone.
- A follower picks the source up again after it restarts, and never sees two Identities in one stream.
- Add mappings to the claim resolution checks in `rs/kixel-net`, so every relay that holds the same claims picks the same source.

Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: a mapping handle on `origin::Producer`, behind `_kixel`. Wire: an optional target on `Claim` in the unpublished `kixel-00-wip`.

## Waiting

- Maintainer: With `staging/cam` mapped onto `cam`, is a grant on `staging/cam` enough to read it, or must the reader also hold one on `cam`? The answer also holds for dialing and pushing through a mapping.
  - The new name is enough (Recommended) - whoever declares the mapping must be allowed to read `cam` and to publish at `staging/cam`, so it could already copy the media there itself. A mapping gives nobody media that its declarer could not give them, and it lets a reader have one name without the rest.
  - Both names - a mapping then never widens what a reader's own grants reach, but every reader needs a grant on the source, so a mapping cannot share one broadcast out of a private prefix.

## Related

- [Map tunnels, flows, and pushes onto another path](/quest/0.22.x/kixel-mapping-calls.md) - the same target on the other services' claims
- [List the broadcasts behind a mapping](/quest/0.22.x/kixel-mapping-listings.md) - what readers see when they browse the new name
- [Choose a route by where it was cached](/quest/0.23/cache-routing/README.md) - picks between routes of one broadcast, and sees only the source's path
