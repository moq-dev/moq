---
title: Identity and Recovery
description: Choose stream identities so restarts, failover, and on-demand jobs never corrupt caches or mix streams
---

# Identity and recovery

Relays cache groups by broadcast path, track name, and group start, and subscribers resume across route changes by asking for the first frame they lack. That works only while every source of a name serves identical bytes.

## A stream is a path and an identity

Every announced route carries a **publisher identity** (an opaque UTF-8 string up to 256 bytes) naming one continuous timeline of groups at a path, plus an **epoch** counter within that identity.

- **New stream, new identity.** By default, every broadcast generates a random identity and keeps it across reconnects. A restarted process or encoder whose timestamps start over gets a fresh identity.
- **Replicas share one identity.** One broadcast distributed through multiple relays or CDNs keeps the same identity on every route, allowing seamless mid-group failover.
- **Stable identities are a strict promise.** Only supply a stable identity (`RouteOptions::with_identity` in Rust, `origin.route(path, { identity: { id, epoch } })` in JS) if timestamps strictly continue across restarts, incrementing `epoch` on every restart so relays prefer the live run. Never share an identity between two independent encoders (even fed the same source).
- **Never reuse a name for different content.** MoQ has no cache invalidation. Use a new identity for a new stream, or a new track name when a track's decoder config changes.

| Situation | Identity | What subscribers see |
| --- | --- | --- |
| One broadcast reconnecting | Same generated identity | Same stream; subscriptions resume. |
| One stream via multiple relays or CDNs | Shared across routes | Seamless failover from the first missing frame (`moq-lite-07` and newer). |
| Restarted or replaced publisher | Fresh identity | Restart event; followers switch to the new stream cleanly. |
| Independent redundant encoders | One identity each | Two independent streams; see [Redundant ingest](/setup/redundancy). |

Identities travel on `moq-lite-07` and newer. Over older versions or `moq-transport`, the receiving relay mints an identity per announcement, so reconnects and route switches through those hops appear as restarts rather than seamless resumes.

## Choosing a route

Every node resolves a path in the same order so a mesh agrees without a coordinator:

1. **Longest matching prefix.**
2. **Highest epoch** within the same identity.
3. **Health and rank**: reachable and non-draining routes first, then highest link priority, lowest cumulative link cost, local broadcasts, shortest hop chain, and finally a deterministic Rendezvous Hash of `(path, identity)` so pools spread load consistently across relays.

See [Routing and federation](/concept/routing) for how link priorities and costs work across a cluster.

## Readers: follow or hold

Choose the reader mode that matches your application:

- **Follow the path** (`follow(path)`) for players that should outlive any single publisher run (`@moq/watch`, `moq play`, `moqsrc`). A follower emits a new broadcast each time a different identity takes over, letting you reset decoders and buffers cleanly, and waits when the path goes offline. Same-identity route failover happens transparently underneath.
- **Hold one stream** (`request(path)`) for recorders and exporters that must never splice two independent streams together. It stays pinned to one identity until that stream ends, then fails so you can decide whether to request again.

You can also pin `request` or `follow` to a specific identity to refuse any other stream.

## Work on demand

A worker can **claim** a prefix (such as `transcode`) to advertise capability without enumerating inventory. When a subscriber requests `transcode/alice`, the worker receives the request and spawns a job announcing the exact path under its own identity:

```rust
let claim = origin.claim("transcode", RouteOptions::default())?;
while let Some(request) = claim.requested().await {
    // A stream of its own, hidden until its tracks exist.
    let job = request.route(RouteOptions::hidden())?;
    let video = job.broadcast().create_track("video", info.clone()).context("video exists")?;
    // Announces the exact path and releases the waiting request, which resolves the job.
    job.announce()?;
    spawn(run_job(video, job));
}
```

JavaScript mirrors this with `origin.claim()`, `request.route({ hidden: true })`, and `job.announce()`.

- Remote readers of on-demand paths should use `follow(path)`: the initial request resolves through the claim and restarts onto the job's exact route as soon as it announces.
- Ending one job withdraws only its path; the claim keeps answering future requests.
- Multiple workers claiming the same prefix automatically form a **pool**: Rendezvous Hashing spreads paths across workers deterministically, and a full or crashed worker withdraws its claim so requests shift to healthy peers.
