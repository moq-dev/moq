---
name: moq
description: Build live video, audio, and real-time data apps with Media over QUIC (MoQ). Use when adding live streaming, conferencing, voice AI, or real-time pub/sub to an app; when integrating the @moq/* npm packages, moq-* Rust crates, or the Python/Kotlin/Swift/Go/C/C++ bindings; or when running a moq-relay server or a gateway (RTMP, SRT, WebRTC, HLS, OBS, GStreamer, ffmpeg).
---

# Media over QUIC (MoQ)

In a MoQ checkout, follow the root and nested `AGENTS.md`. Use
`doc/setup/repository.md` to locate code and `doc/setup/dev.md` for checks.
Prefer that checkout's source and docs for its branch.

## Choose one bundle

- Rust applications - https://doc.moq.dev/llms-rs.txt
- TypeScript and browser apps, including public signatures - https://doc.moq.dev/llms-js.txt
- Relay deployment, CLI and troubleshooting - https://doc.moq.dev/llms-ops.txt
- Wire implementation - https://doc.moq.dev/llms-drafts.txt

For bindings, individual Markdown pages and retired names, use https://doc.moq.dev/llms.txt.
Reserve https://doc.moq.dev/llms-full.txt for cross-language work.
Find examples at https://doc.moq.dev/setup/examples.md. The site tracks `main`.
Verify calls against the installed types or matching docs.rs version and flags
against `--help`. Say what you couldn't verify.

## Choose a layer

- Browser video or audio? Start with `<moq-watch>` and `<moq-publish>`. Use `@moq/watch` and `@moq/publish` for custom UI, `@moq/room` for meetings.
- Encoded media? Use `hang` / `@moq/hang` for catalogs and containers, `moq-mux` for format conversion. End media broadcast names in `.hang`.
- JSON? Use `moq-json` / `@moq/json`. For raw tracks use `moq-net` with `moq-tokio` in Rust, `@moq/net` in JS. `moq-lite` names the protocol. Do NOT install the retired `moq-lite` crate, `@moq/lite`, `moq-native` or `moq-token`. Use `moq-auth` for Rust tokens.

## Avoid common mistakes

- In 0.22.x only, use `--features async` for async wrappers in `moq-net`, `hang`, `moq-json`, and `moq-mux`; 0.23 removes the feature and always includes them. `moq-tokio` enables `moq-net/async` itself and has no `async` feature.
- The session reads local broadcasts via Rust `with_publisher(&origin)` or JS `publish: origin.consume()`. It writes remote broadcasts via `with_subscriber(origin)` or `consume: origin`.
- Create routes with `RouteOptions::hidden()` or `{ hidden: true }`, add tracks, then call `route.announce()`. Keep the `Route` while publishing, `track::Finished` while listing a finished track, and each accepted `Session` until `closed()` resolves.
- Call `group.finish_at(next_start)` before opening the next group. Default `max_age = 0` is live-only. For replay, retain history and request it. `Range::ALL` asks newest first (descending). Use `.ordered()` for in-order reads.
- Treat a single failed group as a gap and continue to the next independent group. For retry policy use Rust `err.retry()` or JS `Errors.retry(err)`. Never match error variants.
- Scope broadcast names under the relay URL path. Mint credentials on the backend. Use `tokens: [token]` or a rotating `Signal<readonly string[]>` on `new Connection`, then set `el.connection` on web components. Avoid `?jwt=`. Offering pre-07 versions can still copy the first token into the URL.
- Pass the track (`Track.Consumer`) to `Snapshot.Consumer`, `Stream.Consumer`, or `Window.Consumer`, which subscribe themselves with their `subscription` option. For clock-stamped snapshot/window writes on timed tracks use `next(track, Time.Timestamp.fromInstant(Clock.now()))` with `next` from `@moq/json` and `Clock` and `Time` from `@moq/net`. This measures monotonic milliseconds since `Instant.ZERO`, independent of wall time.
- `Room.Local.enabled` defaults to `false`. Enable joining and camera or microphone capture separately.
