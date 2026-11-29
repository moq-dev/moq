# [L] Connect resolves once the first session is established

## Goal

In Rust, `client.connect(url).await?` resolves only once the first session is established and returns the `Connection`, replacing the sync `Client::connect` plus `Connection::established()` pair. FFI `MoqClient::connect` resolves the same way, in every binding. The first connect keeps today's address walk: a peer's answer (`Verdict::Settled`, such as a refused credential) ends the walk with that error, while `Verdict::Retry` or `Verdict::Unusable` moves on to the next address. It returns `Err` once the walk fails or the peer closes a session before establishing it, and is never retried, `Dials` included. Only an established session reconnects, and only when reconnect is enabled (still the default).

Non-goals: wire changes, an awaitable first connect on JS's reactive `new Connection({ url })`, and libmoq's ABI, which stays additive-only and adapts internally.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`):

- ✅ Make the first connect awaitable in Rust and FFI, leaving JS's reactive `Connection` and libmoq's ABI out (rejected: also giving JS an awaitable first connect, which fights its signal-driven, pooled handle built synchronously by the publish/watch elements; Drop). Why: calling a sync `connect` and then awaiting `established()` anyway is clumsy, and a caller who skips `established()` only learns of a bad URL or refused credential through `closed()`.
- ✅ `Client::connect` returns a `Connecting` that implements `IntoFuture<Output = Result<Connection>>`; dropping it cancels the dial (rejected: a plain `async fn connect`, which loses first-dial progress). Why: the relay's `/nodes` (including the token-renewal replacement leg in `rs/moq-relay/src/cluster.rs`), libmoq's status callback, and the gst sink's `status` read per-attempt progress during the first dial.
- ✅ `Connecting` exposes `monitor()` plus the handles that already survive reconnects: `allocator()`, `send_bandwidth()`, `recv_bandwidth()`, `viewers()`, `tokens()`, `auth()` (rejected: `monitor()` only). Why: the gst sink and `moq-cli`'s `spawn_moq` hand `allocator()` to tracks they publish while the dial runs; these are the same objects the `Connection` returns, so no new state.
- ✅ Delete `Connection::established()` and `poll_established()` (no `foo_with_x` or shim).
- ✅ FFI `MoqClient::connect` is a plain async call that resolves on establishment, with no first-dial progress object (rejected: a `MoqConnecting` with `state()` and an async `established()`, which brings back call-then-wait in every binding). Cancelling the call or `MoqClient::cancel()` stops the dial; `MoqSession::state` covers everything after.
- ✅ Drop the `Dials` exception, so a policy given `Dials` also fails fast until a session is established, in Rust (`rs/moq-net/src/reconnect.rs`, `walk_failed` and `end`) and JS (`js/net/src/connection/reload.ts`, which documents the same exception) (rejected: keeping it, so `connect().await` would wait through retries). Why: one rule, nothing in the repository uses `with_dials` outside tests, and an app that wants to retry its first connect calls `connect` again (with `Dials`, a fresh `Dials` queue and signer, since a failed connection keeps its queue claimed; say so in the `Dials` docs). Update the `Dials` docs and `rs/moq-net/verify/reconnect/Handover.tla` (`Retries == established \/ Dials`) and run `/verify-reconnect`.
- ✅ Keep reconnect on by default (`Client::with_reconnect` true, FFI `MoqClientConfig::once` false) (rejected: opt-in reconnect). Why: every long-lived caller wants it; only CLI one-shot commands turn it off.

Implementation notes (agent):

- Callers that overlap setup with the dial (`moq-boy`, `moq-cli transcode`, `moq-bench`) either await first or `try_join!` the connect with their setup; prefer the simpler one unless startup measurably regresses. A bad URL now fails before their pipelines start.
- `moq-cli fetch` keeps a separate handle to close gracefully if its deadline hits mid-setup; with `Connecting`, a timeout drops the dial, which is fine since nothing is established yet.
- The relay drain counts a link before its first dial (`serve_link`), which stays as is. Its token-renewal leg becomes a `Connecting` it polls alongside the live leg.
- `Client::publish` and `Client::consume`, which call `connect` on the configured URL, return `Option<Connecting>` the same way.
- About 50 files call `.established()` or `connect(..)`, mostly tests; that migration is mechanical. Update `doc/` examples and the binding tests that waited for `Connected` after `connect`.

Public API: breaking in `moq-tokio` (`Client::connect`, `Client::publish`, and `Client::consume` return `Connecting`; `Connection::established`/`poll_established` removed), `moq-net` (`Dials` no longer retries a first dial), `@moq/net` (same `Dials` behavior), and `moq-ffi` (`MoqClient::connect` resolves on establishment and returns the first dial's error). Migration: replace `client.connect(url).established().await?` with `client.connect(url).await?`, and take a monitor or persistent handle before the first session from `Connecting`. Record the error moving from `closed()` to `connect()` in [BREAKING.md](/BREAKING.md) section 1.5, since FFI's signature stays the same. Wire: none.

## Related

- [Reconcile moq-net, @moq/net, and @moq/clock breaking APIs](/quest/m2/api-audit/net-and-clock.md) - other `moq-net`/`@moq/net` breaking changes before the cut
