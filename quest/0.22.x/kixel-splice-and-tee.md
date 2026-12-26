# [L] Let a relay splice a broadcast into a push and tee a push into a broadcast

## Goal

Whoever pushes a track can have a relay do the carrying, as Linux's `splice` and `tee` move data between pipes without passing it through the program:

- **Splice**: "push to `transcoder/in`, from the track `video` of `studio/cam1`". The relay reads the broadcast and pushes it. The media never crosses the link of whoever asked, and the camera need know nothing of the transcoder.
- **Tee**: "publish this push at `monitor/cam1` too". The relay offers what passes through as a broadcast that anyone granted may read. The sender sends it once, and a slow reader never slows the listener.

A push can have both, and the listener cannot tell either from an ordinary push. A splice or a tee does only what whoever asked could do itself by carrying the data, needs the same grants, and lasts as long as the push it is part of.

Non-goals: splicing or teeing the bytes of a tunnel, which only its two ends understand; asking for a tee of a push one is no end of; a splice or tee that outlives whoever asked; and `moq-lite` or IETF sessions.

## Plan

Decided 2026-12-26 (maintainer), if the question under Waiting is answered yes:

- ✅ A relay does it, so neither end changes (rejected: whoever asks reading and pushing the data itself; the listener reading the broadcast with rights lent by whoever pushes, which every listener would have to support).
- ✅ Only tracks. What is continuous is a push, and a tunnel keeps to a request and its answer.
- ✅ They are called **splice** and **tee** (rejected: "link", which joins two peers; "redirect", which sends a client elsewhere).
- ✅ Only an end of a push can tee it, since it could copy the data by hand. Anyone else would be listening in.

In a relay, a push and a broadcast's track are both a `track::Producer` (`Switch::poll_publish` in `rs/moq-net/src/link/push/switch.rs` takes one), so the two meet without converting anything.

Recommended shape, which the implementer may change:

- **At the first relay of whoever asks.** It knows that client's grants, and the client's pushes pass through it already. An optional source (path and track) and an optional tee path travel on `PUBLISH` from an edge to its relay alone. No relay sends either to another, so nothing between relays changes and no relay is newly trusted. For a listener's tee, the path travels on its `PUBLISH_OK`.
- **Rights.** A splice needs `Push` on the target and `Subscribe` on the source, read as that client would read it, its mounts and [mappings](/quest/0.22.x/kixel-mappings.md) included. A tee needs `Publish` on its path as well. Refuse the whole push with `UNAUTHORIZED` if one is missing, and end it when one narrows.
- **A relay or nobody.** A link to another device that is no relay for the client cannot do this. The receiver refuses with `NOT_SUPPORTED` rather than read with rights of its own, and a client with several links asks one that goes to a relay.
- **A splice is demand from the moment it is asked for.** `PUBLISH` says the track's priority, max age, and timescale, so the relay has to learn them from the source first, and that wakes a publisher that works on demand. The push opens once the source has the track. The relay subscribes to the groups only when the listener accepts, and lets go of the source at once when it refuses. The listener's priority, order, and `Max Delay` become the subscription's, live changes included.
- **A splice keeps the source's `Identity` and epoch**, and ends when that run of the source ends, saying so. Whoever asked decides whether to splice in the next run.
- **A tee is a broadcast like any other**: announced under the asker's Identity while the push is open, cached for its readers, and dropped with the push. The groups forwarded to the listener are still kept for nobody else. A media catalog stays with whoever asked, whose own broadcast can name the teed one through a rendition's `broadcast` field.
- **Accounting and limits.** Count what a splice reads as that client's egress, since a few bytes can start a large stream, and hold both to the client's limits on pushes.
- **One meaning on the wire and in the API.** The audio docs call joining samples a splice, and [moq-publish.md](/quest/0.23/moq-publish.md) joining a publisher's runs. Those are other layers, so leave them, but name nothing else about a push a splice.
- **Where the code goes.** `kixel-net` knows nothing of tracks and stays so. The join belongs beside `Carried` in `rs/moq-relay/src/kixel.rs`, where a client's grants, the origin, and the push switch meet.
- Specify it in "MoQ Push" and "Push Messages" of `drafts/draft-lcurley-kixel.md`, whose "Routing a Push" forbids serving a pushed Group to a subscriber and needs this one exception, and in "Security Considerations", and document it in "Pushes" in `doc/bin/relay/cluster.md`.

Tests:

- A client splices one device's broadcast into a push to another device's listener across three relays. The client's link carries no groups, and the listener gets the groups, order, and timestamps a direct push would give.
- A publisher that works on demand is woken by the splice, is asked for no group until the listener accepts, and is let go when the splice is refused or ends.
- Each missing right refuses the push. Narrowing each one ends it, and nothing else.
- A source that restarts, one that never appears, and one whose track is compressed, which a push cannot carry, each end with a reason.
- A tee is read by two subscribers, one of them stalled, while the listener misses nothing. A push that is refused never announces one, and one that ends withdraws it.
- A splice with a tee, a tee asked for by the listener, and two tees of one push, one from each end.
- A tee path where the client may not publish, and one where a broadcast already is.
- An edge that sends a source over a link to a device that is no relay is refused, and that device reads nothing.

Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: a source and a tee on `push::Offer`, and a tee on what a listener accepts with, behind `_kixel`. Wire: optional fields on `PUBLISH` and `PUBLISH_OK` in the unpublished `kixel-00-wip`.

## Waiting

- Maintainer: pushes and broadcasts are kept fully apart today: a relay never serves a pushed track to a subscriber, or shares one across the two services (decided 2026-12-24 in [moq-publish.md](/quest/0.23/moq-publish.md)). May a relay join them where an end of the push asks it to?
  - Yes, when asked, at the asker's own relay (Recommended) - every other push stays apart, nothing changes between relays, and it saves carrying a stream to a client only to send it back
  - No, keep them apart - whoever wants this runs a program that subscribes and pushes, and pays for the data twice on its own link

## Related

- [Tell a push listener who is publishing](/quest/0.22.x/kixel-push-metadata.md) - a spliced push names whoever asked for it, in either order
- [Map one path onto another in the relays](/quest/0.22.x/kixel-mappings.md) - the same rule for names: relays do what a client could do by carrying the data
- [Let a program embedding the relay push and listen](/quest/0.22.x/kixel-relay-push.md) - for a program that must change the data on its way
