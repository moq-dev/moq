# [L] Add datagrams, track lists, on-demand tracks, FetchHandler, deflate, and the cache governor to rattle/moq_host

## Goal

A node of `rattle/moq_host` does all that `rs/moq-net` does for its own publishers and readers, and for peers of `moq-lite-01` to `-07`. It gains:

- datagram tracks (`live_datagrams`) and the `0x8` Tracks Stream
- tracks that a publisher makes once someone asks, and a `FetchHandler` that answers for groups a track no longer holds
- compressed tracks (`Compression::Deflate`) from a local publisher to every version
- a governor that shares one memory budget among all tracks
- tests of failover and `GOAWAY`, and of the four fixes that [#15076](https://github.com/moq-dev/moq/pull/15076) landed without a test of their own

Non-goals: sessions of `moq-lite-08`, `kixel-00`, and `moq-transport` ([moq-host-protocols.md](/quest/0.23/moq-net-redesign/moq-host-protocols.md), in parallel), and all of `rs/moq-net`, its API, and its callers ([cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)).

## Plan

**Decided 2026-12-31 (maintainer):** ✅ split what `rattle/moq_host` still lacks into two additive quests that run in parallel, this one and [moq-host-protocols.md](/quest/0.23/moq-net-redesign/moq-host-protocols.md), and keep `cutover-rs.md` as the one breaking PR (rejected: a 3-way split; doing everything in one `cutover-rs.md` PR).

### Working beside moq-host-protocols

Both quests carry this section, and either may land first.

- **Shared first commit.** Whoever is claimed first makes these two changes, which change no behavior, as the first commit of its PR and pushes it at once. The other cherry-picks that commit.
  1. `src/pulls.rt` gets `Pulls`, the one `FetchHandler` that a `Track` gives its `Coalescer`. It wraps today's `moq_wire_lite::fetch::Fetches`, and has one place that decides who answers a fetch and one that takes an `Answer` from someone other than `Fetches`. Features adds the local handler there, protocols adds the newer sessions.
  2. In `origin.rt`, the bool in `Title` and the one in `Origin.conns` become an `enum Kind { Groups, Sizes }` and the set of kinds that a session can bring. Features adds `Datagrams`, protocols adds `Times`.
- **Features owns** new modules for datagram tracks, track lists, and the governor, what a publisher or a local handler does with a `Track` (`publish`, `append`, on-demand requests), and their `Need` variants in `session.rt`.
- **Protocols owns** `wire.rt`, `Session::new` and `connect`, `Serve.serving` and `Source.feed` in `track.rt`, new modules for the newer sessions, `ext`, and the `versions!` macro in `tests/relay.rs`.
- **Both touch** `snek.toml`, the `rattle_miri_moq_host` paths in `quest.toml`, the module list in `src/main.rt`, `src/errand.rt`, `tests/net/mod.rs`, and the `moq_host` row of `rattle/README.md`. Take both sides there. Never merge the records under `mir/` by hand: run `snek prove --write moq_host` and `snek upload` again. New tests go in new files.
- **What needs both** is datagram tracks and track lists over the newer sessions (`moq_lite08::{Cast, Listing}`, `moq_wire_ietf::{Datagrams, Pull::list}`), and local deflated, on-demand, and `FetchHandler` tracks that such a peer reads. Whoever lands first refuses datagrams and lists there as not supported, and whoever lands second wires them, tests all of these, and removes the refusals. `cutover-rs.md` starts with none left.

### Datagram tracks

- Add an object with a lock of its own around `LiveDatagrams`, beside `Track`. `rattle/lite07_cases/src/cast.rt` (`Cast`) has the logic, and `world.rt` there shows how sessions use it.
- Replace the empty `Taking::datagram`, and the `NotSupported` that `session.rt` gives to `Event::Datagrams`. `wire.rt` already has the calls (`datagrams`, `describe_datagrams`, `datagram`, `finish_datagrams`, `recv_datagram`).
- `moq-lite-05` and `-06` send datagrams beside the `SUBSCRIBE` stream of a group track. One upstream subscription then feeds both objects, and ends only once neither needs it.
- A viewer that lags loses the oldest datagrams, never more memory. Keep the bound of `Cast` (`KEPT`) and `MAX_DATAGRAM_BYTES`.

### Track lists

- Move `Catalog` and `Lister` from `rattle/lite07_cases/src/list.rt` into a new module, and answer `Event::Tracks` and take `Listed`, `TracksEnded`, and `TracksLost` in `session.rt`.
- The harness only passes on what an upstream lists. Here a node also lists the tracks that its own publishers made. A list never asks a publisher for one, and leaves out those that only exist because someone asked, as [the draft](/drafts/draft-lcurley-moq-lite.md) says.
- One upstream list serves all that ask for it, moves to another source when its own is lost, and tells a viewer only what changed.

### Tracks on demand and FetchHandler

- A subscription, a fetch, or a question about a track that a local broadcast hasn't made asks the publisher once. It waits until the publisher makes the track or refuses it. Today all three fail: `take()` (at the `TODO`), `fetch()` on a local `Answer`, and `describe()`. The requests of `rs/moq-net/src/model/broadcast.rs` (`poll_requested_track`, `poll_requested`) show what callers need. Datagram tracks work the same way.
- A request ends when the last one who asked leaves, and when the broadcast ends.
- Pass a refresh on to a local publisher too, which `ask_refresh()` drops today.
- A track may have a local handler for groups that it no longer holds. Rust gets events to pull (open, more, pause, cancel) and answers with bytes, since it can't build a slab-backed `Answer`. It must be enough for `rs/moq-archive` and `rs/moq-transcode` to move onto at the cutover: a missing group that is final or may be tried again, a group whose start is known before its end, and frames that go out as they arrive.
- A slow reader pauses the handler, and nothing buffers a whole group.

### Deflate

- `append` takes the inflated size of a frame. Today it always passes `None`, which `live_track::frame::Frame::fits` refuses on a track that `publish` calls deflated, so such a track can't have a single frame.
- Rust deflates and inflates, and Rattle only carries bytes. A `moq-lite-07` peer gets the compressed bytes as they are. For older ones the host inflates at `Out::Inflate`. A group that isn't held from frame 0 can't be inflated, so it isn't served to them.
- Port the `Inflater` of `rattle/lite07_cases/tests/relay/inflate.rs` into `tests/net/` with `flate2` as a dev-dependency, in place of the panic at `Out::Inflate`. If protocols did so already, use its port.

### Governor

- One governor divides a budget among the `Shard`s of all tracks with `group_cache::cache::Rebalance` and `group_cache::meter::Meter`. It is the last lock taken, and no frame takes it.
- The sum of what tracks may hold never exceeds the budget: one grows only after another has shrunk. A budget of 0 keeps nothing, and live readers and fetches still work.
- A track that nobody touches still shrinks, so the host is told which tracks to visit.
- Give the totals that the `moq_relay_cache_*` gauges of `rs/moq-relay/src/cache.rs` need. Which floors and pins of its `governor()` to keep is for the cutover.

### Failover and GOAWAY

- Port what `rattle/bridge_cases/tests/failover.rs` covers to whole nodes: a session that is cut, one that says `GOAWAY`, a route that is retracted, and a better route, each while groups flow, during a fetch, and within a group (`Start::Position`). Readers miss no frame that some source still has and get none twice, and nothing is left over afterwards.
- Wire `health_monitor::Monitor`, which leaves a source that has stalled. `track.rt` passes `None` everywhere a monitor could go. `rattle/bridge_cases/src/world.rt` shows how to use it. No frame may wait for a lock that all tracks share.
- Add a test for each of these fixes from `#15076`, and show that it fails with the fix undone:
  1. the share of waiter numbers that each reader has at the coalescer (`WAITERS` in `track.rt`)
  2. a fetch whose parts come from two sessions (`Fetches::go_further`, `is_fetching`)
  3. a refresh across a change of source (`ask_refresh`)
  4. a fetch that would go back to whoever asks for it (`is_circular`, `strand`)

### Rules and checks

- Locks are taken in the order session, track, datagram track, track list, origin, governor. Document it where `src/main.rt` documents today's order.
- Everything is `#![never_panics]` and `#![total]`. Bound what a peer can make a node hold (requests, lists, datagrams) by its credit or a documented limit.
- Run the new tests for every version from 1 to 7 that has the feature, with one publisher, relay, and viewer at least. Each new invariant gets a negative control: undo it, see a test fail, and name both in the PR.
- Extend the `rattle_miri_moq_host` paths by the new dependencies (`rattle/live_datagrams/` at least), and run `just rattle-rust miri` over the new tests.
- Compare instructions per group with those in `#15076`. The path of a frame doesn't get slower for tracks without these features.
- Run `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, and `just ci`.
- Update the `moq_host` row of `rattle/README.md`, and what `cutover-rs.md` says is done.

Public API: none. Wire: none. `rs/moq-net` doesn't use `rattle/moq_host` yet, so the issues it fixes stay with `cutover-rs.md`.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Related

- [Add moq-lite-08, kixel-00, and moq-transport sessions to rattle/moq_host](/quest/0.23/moq-net-redesign/moq-host-protocols.md) - the other half, in parallel
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - puts `rs/moq-net` on top of this
- [Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records](/quest/0.23/bump-snek-v0-3-0.md) - records all of `mir/` again, so whichever lands second does too
- [Split oversized Rattle .rt monoliths into focused modules](/quest/0.23.x/rattle-split-monolith-modules.md) - keep new parts in modules of their own instead of growing `track.rt`

## Hosts

- linux - `snek prove --check`, Miri, and `just ci` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
