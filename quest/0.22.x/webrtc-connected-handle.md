# [S] Tell an embedder when an accepted WebRTC session connects

## Goal

An embedder that calls `whip::accept` or `whep::accept` can wait for the session's ICE to connect, or learn that the session ended first, while `Response::run` is still running. It can then stop counting a viewer as unconnected as soon as it connects, instead of after the 30 s ICE deadline.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12818](https://github.com/moq-dev/moq/issues/12818)):
- ✅ `Response` gives out a handle before `run()` that resolves once, as connected or as ended first (rejected: a per-address limit on unconnected sessions built into moq-webrtc; closing).
- ✅ "Connected" means ICE connected (rejected: waiting for DTLS too).

Guidance:

1. **API (`rs/moq-webrtc/src/server/mod.rs`)**: `Response::connected(&self)` returns a cloneable `server::Connected` handle, whose `wait(&self)` returns `true` once the session connected, or `false` if it ended first (maintainer, 2026-12-21; rejected: a named two-variant result, which callers would handle the same way). It carries no error, since `run()` already returns the reason. `run()` consumes the `Response`, so document that the handle is taken first, and that nothing resolves until `run()` is polled (or the `Response` is dropped).
2. **Connected means ICE**: resolve when the agent's `Driver::ice` moves `Phase::Establishing` to `Phase::Connected` (called from `Agent::drive`, `rs/moq-webrtc/src/ice/agent.rs`). It means the peer completed connectivity checks. It does not confirm the HTTP client's address, and DTLS may still be unfinished and can still fail, so say both in the docs.
3. **Ended needs no bookkeeping**: let the `Agent` own the signal's only producer (such as a `kio::Producer`), so dropping the agent closes it. This covers an ICE timeout, a DELETE, an ingest stop, an error, and a `Response` dropped without `run()`. `Session::finish_ingest` already drops the agent before a WHIP session lingers, so a session that never connected reports `false` before its linger, not after it. A session that connected stays `true` for every clone, even one that first waits after the session ended.
4. **Docs**: mention the handle in the crate docs' Embedding section (`rs/moq-webrtc/src/lib.rs`).
5. **Tests**: WHIP and WHEP each resolve `true` while `run()` is still running. With no peer, the handle resolves `false` at the ICE deadline on the paused clock. A DELETE before ICE connects resolves `false` without waiting out a long WHIP linger, and dropping a `Response` without running it resolves `false`. A clone that first waits after a connected session ended still gets `true`.

Public API: additive on moq-webrtc's server (`Response::connected`, `server::Connected`). The bundled routers, `moq-cli`, and the dial-out client don't change. Wire: none.

## Closes

- [#12818](https://github.com/moq-dev/moq/issues/12818)

## Related

- [DTLS waits for ICE](/quest/parked/webrtc-dtls-after-ice.md) - changes when DTLS starts, not when ICE connects
