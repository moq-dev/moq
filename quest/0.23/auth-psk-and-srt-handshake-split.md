# [M] Pre-shared key lookup in moq-auth and two-step SRT accept

## Goal

Add an `Event::Key` pre-shared key lookup event (with redacted, zeroized secret response) and a `Request.psk` proved-key-id field (populated only after replay-resistant authentication) to `moq-auth` and `@moq/auth`'s `RequestSchema`, and add two-step `Publish::handshake` / `Play::handshake` -> `serve` methods in `moq-srt` (keeping `accept` as a thin convenience wrapper) so auth-backed gateways can fetch per-connection passphrases for encryption setup and authorize sessions without exposing secrets in clear-text `streamid` or `Grant`.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11153](https://github.com/moq-dev/moq/issues/11153). Placed in `0.23.0` (breaking API phase) because widening `@moq/auth`'s `RequestSchema` discriminated union (`js/auth/src/contract.ts:203-232`) fails `just api-diff --deny` during `phase = "additive"` (`sh/api-diff/breaks.awk:30, 70-76`) and breaks exhaustive TypeScript `switch (req.event)` callers.

Decided 2026-12-08 (maintainer, `/quest-import` of [#11153](https://github.com/moq-dev/moq/issues/11153)):
- ✅ Land in `0.23.0` so Rust `moq-auth` and `@moq/auth` share one clean `Event::Key` variant inside `RequestSchema`, and split `moq-srt` `Publish`/`Play` into `handshake(passphrase)` returning a handshaked handle with `serve(...)` while keeping `accept(...)` as a thin wrapper for callers without an intermediate auth step (rejected: landing in `0.22.x-later` with a separate JS `KeyRequestSchema`; replacing `Publish::accept`/`Play::accept` outright; deferring PSK auth until `kodecs-srt` supports post-proof reject codes).

Verified state on `main`:
- `rs/moq-auth/src/request.rs:19-20, 185-214`: `Request` and `Event` are `#[non_exhaustive]`.
- `js/auth/src/contract.ts:203-232` and `js/auth/api/index.api.md:774-947`: `RequestSchema` is `ZodMiniDiscriminatedUnion<[...4 branches...], "event">`; adding `"key"` is a breaking TS schema change allowed in `0.23.0`.
- `rs/moq-auth/src/serve.rs:733-756`: reference `Server::answer` matches `request.event` and must handle `Event::Key` explicitly (e.g. returning `Denial`/403 when no PSK store is configured so it fails closed).
- `rs/moq-srt/src/server.rs:386-406, 451-468`: `Publish::accept` and `Play::accept` currently combine `self.0.accept(passphrase, direction)` and media serving in one future.
- **Verified `kodecs-srt` constraints**:
  1. `rs/moq-srt/src/srt.rs:310-321, 459-475` calls `AccessControlResponse::Accepted(keys)` on `kodecs_srt::MultiplexListener`, which verifies KMREQ and immediately sends the SRT Conclusion packet (`Action::OpenConnection`). Once the handshake completes, SRT has no handshake reject code: if post-handshake `connect` authorization is refused, the gateway closes/drops the handshaked handle (sending SRT SHUTDOWN) rather than an SRT handshake rejection code. (If a true post-proof SRT reject code is ever needed, file an upstream issue in `kodecs-srt` to split KMREQ verification from sending Conclusion.)
  2. **Replay-resistant proof requirement**: `CipherSettings::new` in `kodecs-srt` 0.3.0 validates AES-KW wrapped key material (`KMREQ`) without binding it to a server-chosen challenge for the current session, so a previously observed `KMREQ` can pass `Publish::handshake` / `Play::handshake` without proving fresh possession of the passphrase. Therefore, keep the `moq-srt` handshake split for encryption setup and post-handshake admission/teardown, and specify/enforce in `moq-auth` and gateway docs/tests that `Request.psk` must be populated **only** after replay-resistant authentication proves fresh key possession for the current session (never solely from a bare `kodecs-srt` 0.3.0 `KMREQ` unwrap).

Implementation guidance:
- **`moq-auth` + `@moq/auth` (Cross-Package Sync in the same PR)**:
  - Add `Event::Key` to `moq_auth::Event` and `"key"` branch to `@moq/auth`'s `RequestSchema` (same session metadata fields: `id`, `transport`, `path`, `query`, `remote`, `local`, `node`, `relay`, `role`), plus a response type (`200 { "id": <key id>, "secret": <secret> }`) parsing `secret` into a redacted, zeroized type (`zeroize` / custom `Debug` redacting bytes) held only until the handshake ends. Older auth servers reject the unknown event so gateways fail closed.
  - Add `#[serde(default)] pub psk: Option<String>` on `moq_auth::Request` (and `psk?: string` on `RequestBase` in `js/auth/src/contract.ts`) so a gateway reports a key ID on `connect` only after replay-resistant proof of fresh possession (parallel to `tls` for mTLS), keeping secrets out of `Grant`, leases, `revalidate`, and `end`. Document the replay-resistance invariant on `Request.psk` and fail-closed expectations in `moq-auth` docs.
  - Update `moq_auth::Client` with a key-lookup helper and update reference `Server::answer` (`rs/moq-auth/src/serve.rs`) to fail closed (`403 Forbidden`) on `Event::Key`.
  - Regenerate `js/auth/api/index.api.md`.
- **`moq-srt`**:
  - Add `Publish::handshake(self, passphrase: Option<&Passphrase>) -> Result<Published>` (and `Play::handshake(self, passphrase: Option<&Passphrase>) -> Result<Played>`, using concise module-scoped handle names) returning handshaked handles whose `.serve(...)` pumps media and whose `Drop` closes the SRT socket cleanly if post-handshake authorization fails. Document explicitly on `Publish::handshake` / `Play::handshake` that completing an SRT KMREQ handshake sets up encryption and is not itself replay-resistant authentication for populating `Request.psk` (file or reference an upstream `kodecs-srt` / SRT fresh-proof follow-up if SRT-only PSK admission is later required).
  - Keep `Publish::accept` / `Play::accept` as thin wrappers delegating to `handshake` + `serve`.
- Add unit and integration tests covering `Event::Key` success/refusal/fail-closed on older servers, `Request.psk` serialization across Rust and JS, redacted/zeroized secret `Debug`, and two-step `moq-srt` handshake + post-handshake accept vs close-on-refusal.

Public API: breaking union expansion (`Event::Key` in `@moq/auth` `RequestSchema`), additive `Event::Key` / key response / `Request.psk` in `moq-auth` and `Publish::handshake` / `Play::handshake` in `moq-srt`. Wire: none (MoQ wire unchanged; auth JSON contract extended).

## Related

- [moq-srt passphrase interop with libsrt and moq-cli option](https://github.com/moq-dev/moq/issues/10761) - related SRT passphrase testing and CLI support

## Closes

- [#11153](https://github.com/moq-dev/moq/issues/11153)
