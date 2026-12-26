# [S] Tell a push listener who is publishing

## Goal

Whoever listens for `kixel-00-wip` pushes learns who sends each one from the publisher's first relay, as whoever accepts a tunnel already learns who dials. A publisher cannot pass for another, so a listener can decide by sender which tracks to take.

Non-goals: which publisher a listener should prefer, `moq-lite` and IETF pushes ([moq-publish.md](/quest/0.23/moq-publish.md)), and browsers.

## Plan

Today `DIAL` carries `Metadata`, which the relay next to the dialer sets from the dialer's grant. `PUBLISH` carries only `Publisher Identity`, which the publisher picks and any holder of a `Push` grant can copy. The draft says so under "Security Considerations", and sends a listener that must know to in-band authentication or one path per publisher.

Decided 2026-12-26 (maintainer): ✅ a listener can trust who publishes to it exactly as an acceptor can trust who dials (rejected: leaving it to each listener to authenticate the Track).

Recommended shape, which the implementer may change:

- **Same field, same rules.** Append `Metadata Count` and its entries to `PUBLISH`, and apply the draft's "Metadata" section to it: an edge omits it, a relay refuses an edge that sends it with `UNAUTHORIZED`, sets it from what it granted that edge at the path, and forwards it unchanged from a relay it trusts. Add an `INVALID_METADATA` refusal to `PUBLISH_REFUSE` at a free code, since `0x5` is `UNINTERESTED` there.
- **Reuse `Role`.** `kixel_net::stream::Role` (`rs/kixel-net/src/stream/driver.rs`) already decides who says what about a dialer. Give it to `push::Switch::attach` (`rs/moq-net/src/link/push/switch.rs`), and pass one from `Tunnels::scoped` in `rs/moq-relay/src/kixel.rs`.
- **Look it up by `push`, not `dial`.** A client may hold several credentials, and `Metadata::dialed` (`rs/moq-relay/src/auth/metadata.rs`) keeps only those that may dial and answers for the last one covering the path. A push needs the same answer from each credential's `push` grant, so the relay cannot pass the tunnels' lookup.
- **API.** `push::Offer` is `#[non_exhaustive]`, so add `metadata` to it and to nothing else. Empty means the publisher is unknown, never that it is trusted. Document that `Offer::identity` is still the publisher's word, so a listener joins a later `epoch` to an earlier one only when both carry the same metadata.
- Update the draft's "MoQ Push", "Push Messages", and "Pushes" security text, and "Pushes" in `doc/bin/relay/cluster.md` and "Connection metadata" in `doc/bin/relay/auth.md`, in the same PR.

Tests, beside the dialer metadata cases in `rs/moq-relay/tests/integration/tunnels.rs`:

- A listener reads the metadata of the publisher's grant, on one relay and across two.
- A client that sends metadata, even empty, is refused, and so is one push whose metadata breaks a rule, without closing the link.
- A client with one credential for `dial` and another for `push` is named by the second when it pushes, and one with `push` alone is named at all.
- Two publishers that use one `Publisher Identity` stay two, each with its own metadata.
- A relay that is not trusted to name dialers is not believed about publishers either.

Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: `push::Offer::metadata`, the role `push::Switch::attach` takes, and `push::RefuseCode::INVALID_METADATA`, all behind `_kixel`. Wire: `PUBLISH` and a refusal code on the unpublished `kixel-00-wip`.

## Related

- [Push and listen from browsers over kixel-00-wip](/quest/0.23/kixel-net/js-kixel-push.md) - shows this to a page that listens
- [End kixel-00-wip pushed tracks without a fixed 250 ms linger per hop](/quest/0.22.x/kixel-push-track-end.md) - changes other messages of the same service, in either order
