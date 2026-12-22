---
title: moq-net
description: Core MoQ pub/sub layer in Rust
---

# moq-net

[![crates.io](https://img.shields.io/crates/v/moq-net)](https://crates.io/crates/moq-net)
[![docs.rs](https://docs.rs/moq-net/badge.svg)](https://docs.rs/moq-net)

Transport-agnostic live pub/sub implementing [moq-lite](/concept/moq-lite) and IETF `moq-transport` behind one API. Media lives above it in [`hang`](/lib/rs/hang).

```bash
cargo add moq-net --features async
cargo add moq-tokio
```

## Key behaviors

- **Origins outlive sessions**: publish routes via `origin.route(path, options)` (or serve subtrees lazily via `origin.claim(prefix, options)`). Dropping a `Route` retracts it; reconnects automatically re-announce live routes.
- **Follow vs request**: use `consumer.follow(path, None)` for players that switch across publisher restarts, or `consumer.request(path, None)` to hold one [publisher identity](/concept/moq-lite#publisher-identities). Pass `Some(identity)` to pin a specific stream. See [Identity and recovery](/concept/identity).
- **Multi-CDN & relaying**: rank connections on one origin with `origin.with_priority(Priority::new(rank))` ([Multiple CDNs](/concept/moq-lite#multiple-cdns)). Enable `proxy` in `origin::Config` only when forwarding broadcasts between peers (like a relay); applications leave it off.
- **Tracks, groups, and `max_age`**: `track::Info::default()` sets `max_age` to `0` (live edge only); set a longer duration (or `None` for no publisher limit) if readers need history. Each hop's cache still evicts by its own limits, so record an [archive](/concept/archives) for lasting history. Tracks are timed (`timescale`) or untimed (`Timestamp::unscaled(key)`). Finish tracks cleanly with `track.finish()`, and end groups with `finish_at(end)` when the exclusive end time is known.
- **Demand & on-demand work**: watch `demand()` on a broadcast, track, or group to gate expensive encoding or bandwidth reservations. A request for a track may only want its info, so wait for a subscription or fill before producing media.
- **One encoder, several connections**: reserve on `bandwidth::Allocator::lowest([a, b])` to follow the most congested connection reading each track. When connections come and go, as a listener's do, reserve on a `bandwidth::Lowest`'s `allocator()` and hold the `Member` that `add(session.allocator())` returns while each session lasts.
- **Group errors are gaps**: an error from reading a group belongs to that group alone; keep reading the next group. An error from the track reader ends the track, except a refused time-start lookup, which changing the subscription's ranges asks again. Never match on error variants.
- **In-band auth (`moq-lite-07`)**: use `session.auth()` to inspect granted [prefixes](/concept/moq-lite#grants-and-listings) and present/renew tokens without reconnecting.
- **Runtime-agnostic**: default features provide `poll_*` APIs and `transport::memory::pair` for in-process testing; enable `async` for `.await` helpers and `Reconnect`.

See the [Rust quick start](/lib/rs/#quick-start), [docs.rs/moq-net](https://docs.rs/moq-net), and the TypeScript twin [`@moq/net`](/lib/js/net).
