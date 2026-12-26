# [S] Let a program embedding the relay push and listen

## Goal

A program that embeds `moq-relay` can listen for pushed tracks and push its own through the relay it runs, as it can already dial and accept tunnels. It can then sit between two relays it belongs to and pass pushes across, without opening a connection to itself. A site's own relay that joins a larger mesh as a client does this for tunnels today, and cannot for pushes.

Non-goals: passing pushes across by itself, limits on what the embedding program holds, and datagram flows.

## Plan

[`Cluster::tunnels`](/rs/moq-relay/src/cluster.rs) returns `Tunnels` (`rs/moq-relay/src/kixel.rs`), whose `accept` and `dial` reach the relay's tunnel switch. Its push switch is a private field beside it with no way in.

Recommended shape, which the implementer may change:

- Add listening and publishing to `Tunnels`, over `push::Switch::listen` and `poll_publish`, with the same types a client's `Port` uses. Paths are absolute, as `Tunnels::dial`'s are.
- Let the caller see whether anything listens at a path before it takes a track (`Switch::poll_listening`), so a program in between holds no groups for nobody.
- Let it give the publisher's own `Identity` and `epoch`, so a passed-on track keeps them.
- Once [a push says who sends it](/quest/0.22.x/kixel-push-metadata.md), say the relay's configured metadata unless the caller gives another, as `Tunnels::dial` does. Whichever lands second adds this.

Tests, beside `rs/moq-relay/tests/integration/tunnels.rs`:

- An embedding program listens at a prefix and takes a client's track, and pushes one to a client that listens. A client at a longer prefix still wins over it.
- A program embedding two relays that are not linked passes a track from a client of one to a client of the other, with refusals, live priority changes, and both ends' closes crossing.
- Dropping the listener withdraws its claim and ends the pushes still waiting for an answer. Those it accepted go on until either end closes them.

Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: listening and publishing on `moq_relay::kixel::Tunnels`. Wire: none.

## Related

- [Tell a push listener who is publishing](/quest/0.22.x/kixel-push-metadata.md) - what this relay says of its own pushes, in either order
