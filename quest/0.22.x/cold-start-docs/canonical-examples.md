# [M] Repair and CI-execute canonical Rust and TypeScript examples

## Goal

Ensure every canonical Rust and TypeScript consumer example and hero quickstart doc snippet demonstrates current `0.22` best practices and actually runs in CI: repair anti-patterns in existing `rs/` and `js/` examples, add missing minimal canonical examples (Rust pub/sub, Rust `Server` accept loop, Rust and TS JSON snapshot/stream/window), execute them as deterministic in-process or simulated-network round-trip tests in `just check`, and make hero quickstart fences in `doc/lib/{rs,js}/` copy-pasteable without hidden-import preludes.

Non-goals: changing public APIs or wire behavior; making tests depend on live internet relays (`cdn.moq.dev`); or editing `demo/relay-free` (owned by [delete-demo-relay-free](/quest/0.22.x/delete-demo-relay-free.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` cold-start LLM doc audit): ✅ repair existing examples, add canonical Rust (`pubsub.rs`, `server.rs`, `state_and_log.rs`) and TypeScript (`snapshot-and-stream.ts`) examples, execute them round-trip in CI, and make hero quickstart doc snippets self-contained without hidden-import preludes (rejected: type-check-only without CI runtime execution; dropping example updates).

Updated 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation): ✅ absorb publishing real decodable H.264/Opus frames in `rs/hang/examples/video.rs` and retain exclusive ownership of `js/json/examples/` (removed from [flagship-examples](/quest/0.22.x/adoption/flagship-examples.md) so the two quests do not collide).

Steps:

1. **Repair and expand canonical Rust examples, executed via `[[example]] test = true`**:
   - `rs/moq-tokio/examples/chat.rs`: call `group.finish_at(next)` *before* opening `next_group` (matching `clock.rs`'s live-subscriber invariant), and note `with_credentials` rather than `?jwt=`.
   - `rs/moq-tokio/examples/clock.rs:97-105`: remove the stale comment claiming `origin::Consumer` cannot consume directly, and update subscribe mode to use `consumer.follow(&path, None)`.
   - `rs/hang/examples/video.rs:1,29` and `rs/hang/examples/subscribe.rs`: fix the run comment to `cargo run -p hang --example video`, use a `.hang` broadcast name (`video-example.hang`), publish valid decodable H.264/Opus frames (e.g., generated synthetic bitstream or encoded test pattern) instead of fake literal `b"keyframe NAL data"` so `video.rs` produces real playable output with `subscribe.rs` or `<moq-watch>`, and ensure `subscribe.rs` skips disabled renditions (`enabled: false`) while keeping `hang::catalog::Reference::track(config, name)`.
   - Add three compact canonical examples:
     - `rs/moq-tokio/examples/pubsub.rs`: end-to-end publisher + `follow` subscriber round-trip showing `RouteOptions::hidden()`, `max_age` + `Order::Ascending`/`.ordered()`, `finish_at` before the next group, held `Route` and `track::Finished`, `with_credentials`, and `Connection::close()`.
     - `rs/moq-tokio/examples/server.rs`: minimal `moq_tokio::Server` accept loop explicitly holding each accepted `Session` until `closed()` resolves.
     - `rs/moq-json/examples/state_and_log.rs`: minimal `snapshot` + `stream` + `window` round-trip contrasting `track::Consumer` vs `track::Subscriber`.
   - Add deterministic `#[cfg(test)]` round-trip tests (using in-process origins or `kio::clock::sim`, no host wall/timers or live network) and set `test = true` on those `[[example]]` entries in `rs/moq-tokio/Cargo.toml`, `rs/hang/Cargo.toml`, and `rs/moq-json/Cargo.toml` so `cargo nextest` executes them in `just check` (matching `clock.rs`).
2. **Repair and expand canonical TypeScript examples, executed under `bun test`**:
   - `js/net/examples/publish.ts`: create the route with `{ hidden: true }`, create the track before `route.announce()`, and keep the finished track live while readers drain rather than calling `track.finish(); track.close()` immediately inside an unawaited helper.
   - `js/net/examples/subscribe.ts`: drop error-class matching (`instanceof Moq.Errors.Stream` / `Dropped` + rethrow), treat any `group.readFrame()` error as a single-group gap and continue to the next group, and show `Moq.Errors.retry(err)` on track/request failures.
   - `js/net/examples/wait.ts`: wrap `group.readFrame()` in `try/catch` so one group reset does not abort the track reader, and update the stale credential-refresh comment from replacing `url` to updating a `tokens` `Signal`.
   - `js/auth/examples/sign-and-verify.ts:6`: import from `"@moq/auth"` instead of `"../src/index.ts"` (ensuring `examples/tsconfig.json` resolves it cleanly).
   - Add `js/json/examples/snapshot-and-stream.ts` (exclusive owner of `js/json/examples/`, checking `examples/tsconfig.json` from `js/json/package.json`) showing `next(track, Time.Timestamp.now())`, `compression: "deflate"`, and `Snapshot.Consumer` (`Track.Consumer`) vs `Stream.Consumer` / `Window.Consumer` (`Track.Subscriber`, including a `Window` chat example).
   - Add in-process `examples.test.ts` suites in `js/net` and `js/json` that invoke the canonical publish/subscribe/JSON example logic against an in-process `Origin.Producer` so `bun test` executes them in `just check` with zero network dependencies.
3. **Eliminate hidden-import preludes from hero doc quickstarts**:
   - Make the primary quickstart snippets in `doc/lib/rs/index.md`, `doc/lib/rs/moq-net.md`, `doc/lib/js/net.md`, `doc/lib/js/json.md`, and `doc/lib/js/room.md` self-contained with real imports, pruning the corresponding hidden prelude lines from `doc/lib/snippets/rust.txt` and `doc/lib/snippets/ts.txt`.
4. **Verify**: run `just check`, `python3 doc/lib/snippets/check.py rust && python3 doc/lib/snippets/check.py ts`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Upgrade and add runnable flagship Rust and TypeScript examples](/quest/0.22.x/adoption/flagship-examples.md) - sibling example quest covering `moq-relay`, `moq-{watch,hls,webrtc}`, and `js/{watch,publish,room}`
- [Fix doc contradictions, add moq-tokio guide and crate READMEs, add entrypoint doc examples, and mark Session must_use](/quest/0.22.x/cold-start-docs/docs-and-api-examples.md) - links to these canonical examples and adds `#[must_use]` on `moq_net::Session`
- [Generate scoped llms-*.txt bundles with TS signature summary and upgrade SKILL.md](/quest/0.22.x/cold-start-docs/llms-bundles-and-skill.md) - bundles the updated hero doc quickstarts
- [Start every route hidden until announce](/quest/0.23/routes-start-hidden.md) - makes hidden routes the default in `0.23`
- [Require an explicit group end on finish and make dropping a group keep its frames](/quest/0.23/group-finish-end.md) - renames `finish_at` to `finish(end)` in `0.23`
