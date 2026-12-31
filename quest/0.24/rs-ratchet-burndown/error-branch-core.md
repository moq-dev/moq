# [M] Replace error-variant control flow with typed outcomes in core transport and relay crates

## Goal

Eliminate every surviving `debt:` error-variant control-flow branch in `sh/rs/error-branch.allow` across `rs/moq-tokio`, `rs/moq-relay`, `rs/kuic`, `rs/moq-auth/src/{client,key}.rs`, and surviving post-`cutover-rs` `rs/moq-net/src/{auth.rs,auth/tokens.rs,coding/decode.rs,coding/reader.rs}` (19 files / 119 baseline hits on `origin/main` `19fc2e9e`, plus auditing any leftover `pub(crate)` `debt:` predicates in `rs/moq-net/src/error.rs`), replacing error matching with typed outcomes at the decision site and proving identical retry, failover, close, and auth-verdict behavior with explicit regression tests.

Non-goals:
- Touching excluded files scheduled for deletion or Rattle cutover: `rs/moq-net/src/{model,lite,ietf}/**`, `rs/kixel-net/src/link/{driver,mod,stream,transport}.rs`, `rs/moq-auth/src/error.rs`, and `rs/libmoq/src/*`.
- Removing legitimate `edge:`, `wire:`, `api:`, or `test:` boundary conversions exempted in `sh/rs/scan.py` (such as HTTP status mapping, `io::ErrorKind` mapping, or wire close-code encoding; see [scan-py-debt-only-allowlists.md](/quest/0.22.0/scan-py-debt-only-allowlists.md)).
- Breaking published `Error` APIs while `version.json` is in `additive` phase (superseded public error-classifier methods on `moq_tokio::Error` / `ConnectError` are deleted in `0.24` `phase = "breaking"` or deprecated if run in `additive`).

## Plan

Re-verify exact file paths and hit counts against `sh/rs/error-branch.allow` on `main` after `0.23` (`cutover-rs.md` and `moq-auth-rattle/rs-cutover.md` may already have changed `moq-net` and `moq-auth`). Follow the typed-outcome pattern already established in `rs/moq-hls/src/import.rs:127-180` (`Outcome` / `Failure` decided where the failure happens so callers never inspect error variants).

### 1. `rs/moq-tokio` (7 files, 67 hits)

- `rs/moq-tokio/src/error.rs` (32), `rs/moq-tokio/src/quic/backend.rs` (13), `rs/moq-tokio/src/websocket.rs` (9), `rs/moq-tokio/src/connection.rs` (5), `rs/moq-tokio/src/failover.rs` (4), `rs/moq-tokio/src/connect.rs` (2), `rs/moq-tokio/src/tcp.rs` (2).
- Produce a typed dial/connection disposition alongside the opaque `Error` at each transport origin (QUIC handshake, WebSocket upgrade, TCP/DNS dial, GOAWAY redirect, session close) capturing retryability (`moq_net::Retry`), auth-rejection / HTTP status, failover attempt list, and clean-close vs cancel semantics so reconnect, race, failover flattening, and token-verdict reporting read the typed disposition instead of matching `Error` variants.
- **Public API boundary (`rs/moq-tokio/src/error.rs` and `rs/moq-tokio/src/connect.rs`)**: `moq_tokio::Error` is a published `pub enum` whose public classifiers (`connect_error()`, `is_auth()`, `status()`, `retry()`) and `ConnectError::is_auth()` are called across crate boundaries by `rs/moq-ffi/src/{error,session}.rs` (and retiring `rs/libmoq`), and cannot classify a public enum without matching its variants (`sh/rs/scan.py` counts variant matches inside `impl *Error`). Expose an additive public typed dial/session outcome (e.g. `DialOutcome` / `ConnectOutcome` or structured failure disposition carrying `Retry` and auth status) and migrate `moq-tokio`'s internal loops and `rs/moq-ffi/src/{error,session}.rs` onto it. In `0.24`'s `phase = "breaking"` (per [cycle-cut.md](/quest/0.24/cycle-cut.md)), delete the superseded error-variant classifiers on `moq_tokio::Error` and `ConnectError::is_auth()` (marking the PR title `!` and documenting migration in `## Impact`, leaving only pure `edge:` conversions like `From<moq_net::link::Error>` if any); if executed during `phase = "additive"`, keep them `#[deprecated]` for `remove-deprecated-apis.md` with zero non-deprecated callers.
- Keep pure backend-to-crate error conversions cleanly separated as `edge:` only if genuinely converting across error types rather than branching for control flow.
- **Regression tests:** keep and expand `rs/moq-tokio/src/error.rs` and `rs/moq-tokio/tests/integration/` tests covering every retry vs settled case (including `408`/`429`/`502`/`503`/`504` vs `404`/`403`), auth rejections (`401`, `403`, `Expired`, `MalformedAuthToken`), `TransportRace` QUIC/WebSocket combinations, nested failover flattening, and clean-close vs `Cancel` reporting to `moq_net::auth::Tokens`.

### 2. `rs/moq-relay` (3 files, 19 hits)

- `rs/moq-relay/src/auth.rs` (15: 12 `edge:`/`wire:` HTTP status & `SessionError` conversions at lines `238-301` + 3 `debt:` control-flow branches at lines `1090` packaged-auth fallback on `Unavailable` and `1323-1324` grant validation `UselessGrant`/`GrantExpired`), `rs/moq-relay/src/auth/refresh.rs` (3 at lines `901-905`), `rs/moq-relay/src/uring.rs` (1 at line `949`: `moq_net::Error::Closed`).
- Return typed admission/revalidation outcomes (`Admitted`, `Refused`, `Unavailable`, `Narrowed`, `Expired`) from auth checks so `auth.rs` and `refresh.rs` route packaged-auth fallback, lease termination, and in-band token refusal without matching error variants; return a typed `SessionEnd::{Closed, Failed(Error)}` for `uring.rs`.
- Lower `rs/moq-relay/src/auth.rs` to its pure HTTP/wire `edge:` conversions (kept under `sh/rs/scan.py`'s mechanical/inline boundary exemption, dropping `auth.rs` from `sh/rs/error-branch.allow`), and drop `refresh.rs` (or keep pure `wire:` code mapping only) and `uring.rs` to 0.
- **Regression tests:** packaged-auth fallback triggers only on server `Unavailable` (not `Refused`/`Forbidden`); grant revalidation maps `UselessGrant` to `Narrowed` and `GrantExpired` to `Expired`; in-band token refusal returns retryable `SessionError::Internal` on `Unavailable` and `SessionError::Unauthorized` on `Forbidden`/`Unenforced`; `uring` worker exits cleanly on normal session close and logs real failures.

### 3. `rs/kuic` (3 files, 16 hits)

- `rs/kuic/src/connection/close.rs` (10 at lines `72-90`), `rs/kuic/src/connection/streams/send.rs` (4: 1 `debt:` at line `828` `poll_acked` + 3 `edge:` `io::ErrorKind` mappings at lines `1089-1090`), `rs/kuic/src/endpoint.rs` (2 at lines `289`, `1054`).
- Pass a typed close transition (`CloseAction::{Close, Drain, StartDraining}`) into `finish_closing` directly from packet processing instead of reconstructing it from `Error` variants; return a typed stream-ack outcome in `poll_acked` (keeping only the pure `io::ErrorKind` `edge:` boundary mapping exempted in `sh/rs/scan.py`, removing `streams/send.rs` from `sh/rs/error-branch.allow`); and return typed packet-decode/accept outcomes in `endpoint.rs` for unsupported-version negotiation and refused accepts.
- Because `kuic` runs per packet (`rs/AGENTS.md` / `rs/kuic/AGENTS.md`), keep hot-path types stack-allocated/copyable with zero extra heap allocation and verify `kuic` benchmarks/tests show no regression.
- **Regression tests:** cover every close-transition case (`ApplicationClosed`, `ConnectionClosed`, `Reset`, `AEAD_LIMIT_REACHED`, `TransportError`, `VersionMismatch`), `poll_acked` when a stream closed vs connection lost, version-negotiation response on unsupported packet version, and refused incoming connection handling.

### 4. `rs/moq-auth/src/{client,key}.rs` (2 files, 4 hits)

- Both `rs/moq-auth/src/client.rs` (2 hits: lines `563` `Error::UselessGrant` and `667` `Error::Refused` / `is_final_grant`) and `rs/moq-auth/src/key.rs` (2 hits: `SigningKey::verifying` matching `crate::Error::Key(KeyError::NoPublicKey)` at line `575`) stay hand-written after [rs-cutover.md](/quest/0.24/moq-auth-rattle/rs-cutover.md), which routes only `error.rs` and the authorization core through Rattle.
- In `client.rs`, return a typed grant-exchange outcome (`AskOutcome::{Granted(Grant), Refused(Refusal), FinalInvalid(Error), Retryable(Error)}`) from `ask()` so `Driver::drive` branches on that outcome directly instead of matching `Error` variants.
- In `key.rs`, add an internal `pub(crate) fn public_half(&self) -> crate::Result<Option<Self>>` helper on `Jwk` (returning `Ok(None)` for symmetric/HMAC keys, while `pub fn public(&self)` maps `None` to `Err(KeyError::NoPublicKey.into())`) so `SigningKey::verifying` handles symmetric fallback via `Option::None` without matching `KeyError::NoPublicKey`.
- **Regression tests:** verify `UselessGrant` surfaces as `Forbidden` refusal, `Refused` terminates revalidation immediately with the refusal detail, malformed/invalid grants finish with `Reason::Invalid`, transient `Unavailable` triggers backoff retries while preserving the existing grant, and `SigningKey::verifying` preserves symmetric HMAC fallback alongside asymmetric public-key derivation and `VerifyUnsupported` refusal.

### 5. Surviving `rs/moq-net/src/{auth,coding}` (4 files, 13 hits) + `rs/moq-net/src/error.rs` audit

- Check what survives after [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) (which explicitly deletes `rs/moq-net/src/{model,lite,ietf}` while `coding/` may be replaced by `rattle/moq_coding` or retained/moved into `rs/moq-wire`).
- On `origin/main`, `rs/moq-net/src/auth.rs` (5 hits at lines `102`, `496`, `1525`) and `rs/moq-net/src/auth/tokens.rs` (4 hits at lines `313`, `599`) match `Error::Stream(StreamError::NotSupported)` and `Error::ProtocolViolation` to distinguish unsupported in-band AUTH fallback and final peer verdicts from transient resets. Represent peer-unsupported in-band AUTH and verdict finality as typed variants on `Answer` / `Phase` / stream outcome (e.g. `Answer::Unsupported`) instead of inspecting `Error::Stream(StreamError::NotSupported)`.
- On `origin/main`, `rs/moq-net/src/coding/decode.rs` (3 hits) and `rs/moq-net/src/coding/reader.rs` (1 hit) branch on `DecodeError::Short` to drive reading more bytes. If `cutover-rs.md` deleted these files, drop their allowlist rows; if they survive in `rs/moq-net` or `rs/moq-wire`, refactor `Decoder`/`Reader` to return a typed `DecodeStep::{Done(T), Short { need }, Err(DecodeError)}` (mirroring `Reader`'s `Recv<T>` enum at `rs/moq-net/src/coding/reader.rs:146`, exposing an additive helper if `Decode` stays public).
- Audit `rs/moq-net/src/error.rs` (split to its `debt:` predicates `retry`/`closing`/`transient` by [scan-py-debt-only-allowlists.md](/quest/0.22.0/scan-py-debt-only-allowlists.md)): after `cutover-rs.md` deletes legacy `model`/`lite`/`ietf`, remove any unused `pub(crate)` `debt:` predicates (`closing`, `transient`, `stream_failed`, etc.) and drop the file from `sh/rs/error-branch.allow` once only wire-code boundary conversions remain.
- **Regression tests:** verify in-band AUTH fallback when a peer does not support AUTH (on older `moq-lite` and on `moq-transport` carrying tokens on requests), final refusal vs stream reset retry, `Tokens::answered` / `TokenWatch` status updates, and short-buffer incremental stream decoding if `coding/` survives.

### Verification

- `python3 sh/rs/scan.py --write` and `python3 sh/rs/scan.py` (confirming 0 remaining actionable `debt:` rows across these 5 crates, outside excluded `rs/moq-auth/src/error.rs` if `rs-cutover.md` has not landed yet)
- `just rs fast kuic`, `just rs fast moq-auth`, `just rs fast moq-net`, `just rs fast moq-tokio`, `just rs fast moq-relay`, `just rs fast moq-ffi`
- `just test interop --all` (if `moq-ffi` is updated)
- `just ci`

Public API: additive typed dial/session outcome on `moq-tokio` (for `moq-ffi` and external callers); removing superseded `moq_tokio::Error::{connect_error,is_auth,status,retry}` and `ConnectError::is_auth` when executed in `0.24` `phase = "breaking"` (mark PR title `!` and document in `## Impact`), or deprecating them for `remove-deprecated-apis.md` if run in `additive`. Wire: none.

## Related

- [#15032](https://github.com/moq-dev/moq/issues/15032) - parent tracking issue (closed by the epic `README.md`)
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - deletes legacy `rs/moq-net/src/{model,lite,ietf}/**` before `0.24`
- [Graduate rs/moq-auth authorization core to native Rattle](/quest/0.24/moq-auth-rattle/rs-cutover.md) - replaces `rs/moq-auth/src/error.rs` while keeping `client.rs` and `key.rs` hand-written
