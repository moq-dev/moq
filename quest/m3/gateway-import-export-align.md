# [M] Standardize gateway Import and Export APIs across moq-srt, moq-rtmp, moq-rtsp, and moq-webrtc

## Goal

Align gateway entry points, config structs, and server/client lifecycles across `moq-srt`, `moq-rtmp`, `moq-rtsp`, and `moq-webrtc` around `moq-srt`'s post-`kodecs-srt` `Import`/`Export` shape, while preserving the domain-justified `whip::Request`/`whep::Request` (SDP offer) and `moq-rtsp::Client::pull(&broadcast::Producer, &catalog::Producer)` (shared multi-rendition catalog) exceptions.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut): ✅ defer gateway `Import`/`Export` unification to `m3` (for the next API phase after `0.22.0`) so it does not collide with [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185) rewriting `moq-srt` onto `kodecs-srt` (rejected: pulling gateway unification into `m2` before `0.22.0`).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185) is merged; unify `moq-srt` and `moq-rtmp` on `Import`/`Export` + `Server::bind(addr, Config)`, move `moq-webrtc::Client::pull` onto `Import`, keep `whip::Request`/`whep::Request` (carrying SDP offers) and `moq-rtsp::Client::pull(&broadcast::Producer, &catalog::Producer)` (multi-rendition shared catalog clock + `End::Jumped`), and gate on `version.json` `phase = "api"` (rejected: forcing all four crates including `moq-rtsp` and WHIP/WHEP onto identical origin-level `Import`/`Export` structs; Drop).

Scope:
- **`moq-rtmp` (`rs/moq-rtmp/src/{server.rs,dial.rs}`):**
  - Eliminate the separate `Pull`/`Push` client structs by reusing `Import`/`Export` across server and client (passing `stream_key` as a method argument on `Client::pull(stream_key, import)` / `Client::publish(stream_key, export)`, and aligning `Export` target semantics with `moq-srt::Export`).
  - Align `Server::bind(addr, Config)`, `Server::local_addr() -> SocketAddr` (infallible, matching `moq-srt`/`moq-webrtc`), `Server::accept`, typed `Reject`, and `wire: Wire` stats where applicable.
- **`moq-webrtc` (`rs/moq-webrtc/src/client/mod.rs`, `server/{whip,whep}.rs`):**
  - Move `Client::pull` from positional `(&self, url, &broadcast::Producer, &catalog::Producer)` onto an `Import` struct matching `moq-srt`/`moq-rtmp` (`origin::Producer`, `Path`, `Ingest`), and reconcile `Client::publish` egress target (`moq_mux::Source` vs `Export`).
  - Keep `whip::Request` / `whep::Request` for HTTP SDP offer/answer endpoints, aligning shared field names (`publisher`, `subscriber`, `broadcast`, `ingest`).
- **`moq-rtsp` (`rs/moq-rtsp/src/client.rs`):**
  - Keep `Client::pull(&self, &broadcast::Producer, &catalog::Producer) -> Result<End>` as the explicit shared-catalog multi-rendition exception, aligning naming/error/config conventions where consistent.
- Update `moq-cli`, `rs/moq-relay`, tests, and docs; run `just test interop --all`.

Public API: breaking in `moq-srt`, `moq-rtmp`, `moq-rtsp`, and `moq-webrtc` (lands in `phase = "api"`; mark `!` and put migration notes in `## Impact`). Wire: none.

## Waiting

- Maintainer: open `version.json` `phase = "api"` (breaking gateway API change; verify `version.json` reports `"phase": "api"`).
