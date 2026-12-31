# [L] Add moq-lite-08, kixel-00, and moq-transport sessions to rattle/moq_host

## Goal

A node of `rattle/moq_host` talks to peers of every version that `rs/moq-net` has to support at the cutover: `moq-lite-01` to `-07` as today, plus `moq-lite-08`, `kixel-00`, and `moq-transport` drafts 18, 20, 22, and 23. Any of them can publish through a relay to any other, with nothing lost that both ends can carry.

Non-goals: datagram tracks, track lists, tracks on demand, `FetchHandler`, local deflated tracks, and the governor ([moq-host-features.md](/quest/0.23/moq-net-redesign/moq-host-features.md), in parallel); turning any version on in `rs/moq-net`, and its API ([cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)); and `Service::MoqPush`.

## Plan

**Decided 2026-12-31 (maintainer):** ✅ split what `rattle/moq_host` still lacks into two additive quests that run in parallel, this one and [moq-host-features.md](/quest/0.23/moq-net-redesign/moq-host-features.md), and keep `cutover-rs.md` as the one breaking PR (rejected: a 3-way split; doing everything in one `cutover-rs.md` PR).

### Working beside moq-host-features

Both quests carry this section, and either may land first.

- **Shared first commit.** Whoever is claimed first makes these two changes, which change no behavior, as the first commit of its PR and pushes it at once. The other cherry-picks that commit.
  1. `src/pulls.rt` gets `Pulls`, the one `FetchHandler` that a `Track` gives its `Coalescer`. It wraps today's `moq_wire_lite::fetch::Fetches`, and has one place that decides who answers a fetch and one that takes an `Answer` from someone other than `Fetches`. Features adds the local handler there, protocols adds the newer sessions.
  2. In `origin.rt`, the bool in `Title` and the one in `Origin.conns` become an `enum Kind { Groups, Sizes }` and the set of kinds that a session can bring. Features adds `Datagrams`, protocols adds `Times`.
- **Features owns** new modules for datagram tracks, track lists, and the governor, what a publisher or a local handler does with a `Track` (`publish`, `append`, on-demand requests), and their `Need` variants in `session.rt`.
- **Protocols owns** `wire.rt`, `Session::new` and `connect`, `Serve.serving` and `Source.feed` in `track.rt`, new modules for the newer sessions, `ext`, and the `versions!` macro in `tests/relay.rs`.
- **Both touch** `snek.toml`, the `rattle_miri_moq_host` paths in `quest.toml`, the module list in `src/main.rt`, `src/errand.rt`, `tests/net/mod.rs`, and the `moq_host` row of `rattle/README.md`. Take both sides there. Never merge the records under `mir/` by hand: run `snek prove --write moq_host` and `snek upload` again. New tests go in new files.
- **What needs both** is datagram tracks and track lists over the newer sessions (`moq_lite08::{Cast, Listing}`, `moq_wire_ietf::{Datagrams, Pull::list}`), and local deflated, on-demand, and `FetchHandler` tracks that such a peer reads. Whoever lands first refuses datagrams and lists there as not supported, and whoever lands second wires them, tests all of these, and removes the refusals. `cutover-rs.md` starts with none left.

### Sessions in general

- `Session` stays the one type that Rust sees, with its calls and `Need`s. Inside, each family gets a module of its own: `wire.rt` keeps `moq-lite-01` to `-07`, and `moq_lite08::Session<Lite>`, `Session<Mesh>` (`kixel_moq`), and `moq_wire_ietf::Link` each get a new one.
- In `track.rt`, `Serve.serving` and `Source.feed` become enums over the families. Nothing else in a `Track` knows which one it serves.
- `Session::new` takes versions as numbers, and Rust picks one before anything else happens. `moq-transport` uses `Version::code()`. `kixel-00` is a service on a link and not a version, so it gets a constructor of its own. Never add it to `moq_net::Version`.
- Bytes that an adapter didn't take stay with the transport, which then gives the peer no more credit. `moq_host` never keeps them.
- `rattle/lite08_cases/src/{hub,node,work,origin,wire}.rt` and `rattle/ietf_cases/src/{hub,node,net,port}.rt` show how sessions join the route table, the bridge, and the cache. Move that logic here rather than writing it again.

### What the adapters lack

`moq_lite08` and `moq_wire_ietf` were only ever driven by a harness that has every track at hand. These changes to them come first, each with a test in `lite08_cases` or `ietf_cases`:

- **A track that isn't locked yet.** A session has to learn which track a stream belongs to before it reads on, so that it can lock that one. `moq_wire_lite` has `Host::may_say` and `Host::may_open` for this. Give both adapters the same, with what they already use to pause a stream (`Early` in `moq_lite08/src/session.rt`, `Next::Wait` in `moq_wire_ietf/src/lanes.rt`).
- **Routes apart from data.** `moq_wire_ietf::engine::Engine::routes` puts the route table in reach of every call, so each frame would take the origin's lock. Only `link.rt` uses it. Take it out of the trait that streams of data need.
- **Compressed tracks over moq-transport.** `serve.rt` and `reply.rt` of `moq_wire_ietf` write a compressed payload as it is, with its compressed length and without saying so. The adapter doesn't offer the `FLATE` option of [draft-lcurley-moq-flate](/drafts/draft-lcurley-moq-flate.md), so it has to write the inflated length and let the host inflate, as `Out::Inflate` does for older `moq-lite` versions. Each group is a DEFLATE stream of its own, also where one `FETCH` stream has several. A group that isn't held from frame 0 can't be inflated, so it isn't served. Whether to offer `FLATE`, as `rs/moq-net` does, is for the cutover.

Changing these crates changes the MIR of their harnesses, so prove and upload `lite08_cases` and `ietf_cases` again too.

### moq-lite-08 and kixel-00

- Map `Auth` onto `Need::Admit` and `Need::Verdict`, and a peer's `GOAWAY` onto `Need::Leave`.
- `connect()` sets `reach: false` for every peer today. Set it to `true` for `moq-lite-08` and for clients over `kixel-00`, which hear of each claim apart. A relay over `kixel-00` may only be told by `CLAIM_REACH` if both ends listed the service in the `Reach` parameter of their `SETUP` ([draft](/drafts/draft-lcurley-kixel.md)), so the constructor for `kixel-00` takes that from the link, as `rs/kixel-net/src/link/plane.rs` does. The harness always says `true`, so don't copy that. Test a relay that lists nothing: it is never sent `CLAIM_REACH`, and its requests without a way are refused at once.
- Give them the credit for unidirectional streams (`set_uni_limit`) and what was acknowledged (`acked`), which decide when a group may open and when a subscription is over.
- `kixel-00` leaves setup, credentials, and routes to the link. Its session takes route messages from Rust and hands them out, and Rust passes on only the streams and datagrams of this service.
- **Timing tracks** (`Kind::Times`): a relay asks its upstream for timing whenever that can carry it, and derives timing from the payload only when it can't. Timing never fills the payload's cache, and never wakes a payload subscription where the upstream has timing.
- **`ext`**: a `Track` keeps the opaque `ext` of the track (4 KiB at most) and of each frame, and passes it on unchanged to all that can carry it. Peers of `moq-lite-07` and older don't get it.

### moq-transport

- Connect the peer in the route table before `Link::new`, and hand `Want::Judge` to the host as `Need::Verdict`.
- `Link::new` needs a random `u128`, so `Session::new` takes a longer seed.
- Call `Pull::give_up` for what `Pull::waiting` still names after a few seconds, by way of `Session::due` and `deadline`. A peer may end a subscription without saying how many streams it had.
- `ext` carries a peer's properties through relays of other versions to a peer of `moq-transport` again.
- Keep a bare `FIN` apart from a reset, on every way between versions.
- `NEW_GROUP_REQUEST` and `DYNAMIC_GROUPS` stay undecided in `cutover-rs.md`.
- No type or name of `moq-transport` leaves this module.

### Tests

New files, over the pipes of `tests/net/`:

- **Every pair.** One publisher, relay, and viewer for each pair of `moq-lite-01` to `-08`, `kixel-00`, and the four drafts. Each covers live groups, the past, a missing group, a clean end, a cut group, and a cut session. Assert what a pair can't carry, too, such as `ext` over `moq-lite-07`.
- **Chains.** Two and three relays with `kixel-00` between them and each other family at the ends, where `ext` and the end of a track have to arrive unchanged. A loop of relays has to settle, and carry each group once per link.
- **Compression.** A compressed track from a `moq-lite-07` peer arrives compressed at `moq-lite-08` and `kixel-00`, and inflated at `moq-transport` and older `moq-lite` versions. If features didn't do so already, port the `Inflater` of `rattle/lite07_cases/tests/relay/inflate.rs` into `tests/net/`, with `flate2` as a dev-dependency.
- **Locks.** A frame takes no lock of the origin, whichever family it comes from or goes to.
- **A second opinion.** Put `rs/moq-net` at both ends of a relay for `moq-transport`, as `rattle/lite07_cases/tests/interop.rs` does for `moq-lite`, outside of Miri. It can't be the other end for `moq-lite-08` or the redesigned `kixel-00`, so check the stream types and setup parameters of `moq-lite-08` against `vectors/protocol/lite08.json`, and say in the PR that nothing else has tried these two.
- **Hostile peers.** Nothing a peer sends makes a session hold more than its credit or a documented limit, or touches another session.

### Rules and checks

- Locks stay in the order session, track, origin, which features extends. Everything is `#![never_panics]` and `#![total]`.
- Each new invariant gets a negative control: undo it, see a test fail, and name both in the PR.
- Extend the `rattle_miri_moq_host` paths in `quest.toml` by the new dependencies (`rattle/kixel_moq/`, `rattle/moq_lite08/`, `rattle/moq_lite08_wire/`, and the `rattle/moq_wire_ietf*/` crates). Run `just rattle-rust miri` with one version of each family in the tests it covers.
- Compare instructions per group over `moq-lite-06` with those in [#15076](https://github.com/moq-dev/moq/pull/15076). The new families don't make the old ones slower.
- Run `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, and `just ci`.
- Update the `moq_host` row of `rattle/README.md`, and what `cutover-rs.md` says is done.

Public API: none. Wire: none. `rs/moq-net` doesn't use `rattle/moq_host` yet, so the issues it fixes stay with `cutover-rs.md`.

## Role

- advice - maintainer requested Claude Opus (`claude-opus-5-6`), never Codex/Astra, for the `moq-net` redesign

## Related

- [Add datagrams, track lists, on-demand tracks, FetchHandler, deflate, and the cache governor to rattle/moq_host](/quest/0.23/moq-net-redesign/moq-host-features.md) - the other half, in parallel
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - puts `rs/moq-net` on top of this
- [Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records](/quest/0.23/bump-snek-v0-3-0.md) - records all of `mir/` again, so whichever lands second does too
- [Split oversized Rattle .rt monoliths into focused modules](/quest/0.23.x/rattle-split-monolith-modules.md) - keep new parts in modules of their own instead of growing `track.rt`

## Hosts

- linux - `snek prove --check`, Miri, and `just ci` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
