---
title: moq-net
description: Core MoQ pub/sub layer in Rust
---

# moq-net

[![crates.io](https://img.shields.io/crates/v/moq-net)](https://crates.io/crates/moq-net)
[![docs.rs](https://docs.rs/moq-net/badge.svg)](https://docs.rs/moq-net)

Transport-agnostic live pub/sub implementing [moq-lite](/concept/moq-lite) and IETF `moq-transport` behind one API. Media lives above it in [`hang`](/lib/rs/hang).

```bash
cargo add moq-net
cargo add moq-tokio anyhow
cargo add tokio --features macros,rt-multi-thread
```

Publish a track and read it back through one in-process origin:

```rust
use anyhow::Context;
use moq_net::{Timestamp, frame::Frame, origin::RouteOptions, track::Range};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let origin = moq_tokio::origin::spawn();

    // Announce only once the track exists. Dropping the route retracts it.
    let route = origin.route("room/alice", RouteOptions::hidden())?;
    let chat = route.broadcast().create_track("chat", None).context("track already exists")?;
    route.announce()?;

    // Subscribe to every group. Pass `None` instead for only the latest.
    let broadcast = origin.consume().request("room/alice", None).await?;
    let mut subscriber = broadcast.track("chat")?.subscribe(Range::ALL).await?;

    // Write group 0, holding one frame and ending before group 1.
    let group = chat.append_group(Frame::new(Timestamp::unscaled(0), "hello"))?;
    group.finish_at(1)?;

    // End the track, holding the result while readers may still ask for its groups.
    let _finished = chat.finish()?;

    while let Some(mut group) = subscriber.recv_group().await? {
        loop {
            match group.read_frame().await {
                Ok(Some(frame)) => println!("{}", String::from_utf8_lossy(&frame.payload)),
                Ok(None) => break,
                Err(err) => {
                    eprintln!("Skipping the rest of this group: {err}");
                    break;
                }
            }
        }
    }
    Ok(())
}
```

To publish or subscribe over the network, attach a session to the origin with [moq-tokio](/lib/rs/moq-tokio).

## Key behaviors

- **Origins outlive sessions**: publish routes via `origin.route(path, options)` (or serve subtrees lazily via `origin.claim(prefix, options)`). Dropping a `Route` retracts it; reconnects automatically re-announce live routes.
- **Follow vs request**: use `consumer.follow(path, None)` for players that switch across publisher restarts, or `consumer.request(path, None)` to hold one [publisher identity](/concept/moq-lite#publisher-identities). Pass `Some(identity)` to pin a specific stream. See [Identity and recovery](/concept/identity).
- **Multi-CDN & relaying**: rank connections on one origin with `origin.with_priority(Priority::new(rank))` ([Multiple CDNs](/concept/moq-lite#multiple-cdns)). Enable `proxy` in `origin::Config` only when forwarding broadcasts between peers (like a relay); applications leave it off.
- **URL credentials & reconnect**: `reconnect::Mode` chooses one-shot (`Once`) or reconnecting (`Redial { backoff, goaway, restart }`) dials, and `reconnect::TargetSwitch` controls failback across address lists. A caller-configured URL carrying `?jwt=` cannot be combined with non-empty reconnect tokens or per-dial signers, including an empty `?jwt=`. A peer-supplied `GOAWAY` redirect may carry its own `?jwt=` alongside configured credentials.
- **Tracks, groups, and `max_age`**: `track::Info::default()` sets `max_age` to `0` (live edge only); set a longer duration (or `None` for no publisher limit) if readers need history. Each hop's cache still evicts by its own limits, so record an [archive](/concept/archives) for lasting history. Tracks are timed (`timescale`) or untimed (`Timestamp::unscaled(key)`). Finish tracks cleanly with `track.finish()`, and end groups with `finish_at(end)` as soon as the exclusive end is known, else hold each until the next append and pass its start. `group::Producer::finish_at(end)` takes `u64` ticks in the track timescale. For the final group, use the exclusive presentation end if known. Otherwise, `group.latest().map_or(group.start + 1, |t| t.value())` uses the next key on an untimed track or the last timestamp already rescaled to the track's timescale. A seek at that timestamp can skip the group.
- **Every message**: the default subscription is live-only too, so an app that wants every message, such as chat, sets both sides: `with_max_age(None)` on the publisher, and `Subscription::from(Start::Time(0))` with [`.ordered()`](https://docs.rs/moq-net/latest/moq_net/track/struct.Subscriber.html#method.ordered) on the subscriber (without it, held groups come newest first). Caches still drop idle groups (after 30 seconds by default), so this replays recent messages, not a full history.
- **Demand & on-demand work**: watch `demand()` on a broadcast, track, or group to gate expensive encoding or bandwidth reservations. `broadcast::Producer::demand_where(|name| ...)` counts only the tracks it names, so a status track's readers don't keep an idle pipeline running. A request for a track may only want its info, so wait for a subscription or fill before producing media.
- **Bounding publishers**: `session::Limits::live_edges` (256 MiB by default) caps the bytes held by the newest groups of a peer's tracks; `origin::Producer::with_live_edges` sets the same bound on an in-process publisher, as the gateways do for each one they ingest. Past it, an in-process publisher drops tracks nobody reads before a catalog its viewers already read.
- **Latest value**: read a status, snapshot, or renewed token with [`.ordered()`](https://docs.rs/moq-net/latest/moq_net/track/struct.Subscriber.html#method.ordered) and `read_frame()`. It reads frames across groups and moves on from a group that was superseded, evicted, or aborted, so only the track's own error ends it.
- **Group errors are gaps**: an error from reading a group belongs to that group alone; keep reading the next group. An error from the track reader ends the track, except a refused time-start lookup, which changing the subscription's ranges asks again. Never match on error variants.
- **In-band auth** lets you inspect granted [prefixes](/concept/moq-lite#grants-and-listings) and renew tokens through `session.auth()`. To require it, pass the result of [`Versions::default().supporting(Version::has_auth)`](https://docs.rs/moq-net/latest/moq_net/struct.Versions.html#method.supporting) to `Client::with_versions` after handling `None` (no compatible version).
- **Publish grants**: an uncovered local broadcast is withheld and logged until a grant covers it. The connection stays up, and requests for that broadcast are refused. Pending token answers settle before the check.
- **Runtime-agnostic**: drive sessions and origins from any executor through the `poll_*` APIs or their `async` twins, and test in process with `transport::memory::pair`.

See the [Rust quick start](/lib/rs/#quick-start), [docs.rs/moq-net](https://docs.rs/moq-net), and the TypeScript twin [`@moq/net`](/lib/js/net).
