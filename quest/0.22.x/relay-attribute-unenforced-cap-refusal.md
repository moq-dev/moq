# [S] Attribute unenforced bitrate-cap refusals to grant label and tier

## Goal

Add a typed `#[non_exhaustive]` `moq_relay::auth::Error::Unenforced` variant carrying the refusing grant's `label`, `tier`, and `caps::UNENFORCED` detail, and wire `Lease::from_grant` and `Refusals::record_auth` to emit and count it so capped credentials refused on transports without a pacer (WebSocket or uncapped gateways) are attributed to their grant's label and tier in relay stats and embedder error handlers.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11150](https://github.com/moq-dev/moq/issues/11150) (follow-up to [moq-dev/moq#10041](https://github.com/moq-dev/moq/pull/10041)). Placed in `0.22.x` as a Wave 1 patch-safe bug fix in shipped code.

Decided 2026-12-08 (maintainer, `/quest-import` of [#11150](https://github.com/moq-dev/moq/issues/11150)):
- ✅ Add a typed `#[non_exhaustive]` `auth::Error::Unenforced` variant carrying `label`, `tier`, and detail, wired into `Refusals::record_auth` and HTTP/session error conversions (rejected: reusing `Error::Refused(moq_auth::Refusal)`, which loses the `caps::UNENFORCED` detail on `Error` and conflates local transport inability with auth-server refusal).

Verified state on `main`:
- `rs/moq-relay/src/auth.rs:177-196`: `auth::Error` is `#[non_exhaustive]`.
- `rs/moq-relay/src/auth.rs:408-413`: `Lease::from_grant` checks `if !Pacer::supports(pacer.as_ref(), caps)` and returns `Err(Error::Forbidden(caps::UNENFORCED.into()))` before constructing `Granted`, dropping `grant.label` and `grant.tier`.
- `rs/moq-relay/src/refusals.rs:61-79`: `Refusals::record_auth` extracts `tier` and `root` (stats `label`) only from `auth::Error::Refused(refusal)`; `Error::Forbidden(_)` falls back to `Tier::default()` and `Path::empty()`.
- `rs/moq-relay/src/auth.rs:556-560`: revalidation of an already-admitted session ends the live lease with `caps::UNENFORCED.into()` (`lease::Reason`) rather than returning an admission `auth::Error`; that path terminates an existing session whose `end` event and session stats already carry the admitted grant's label and tier, so keep this quest scoped to initial admission refusals in `Lease::from_grant` / `Refusals::record_auth` (and note explicitly in tests/docs that revalidation lease-end reasons remain session terminations rather than admission refusals).

Implementation guidance:
- Add a `#[non_exhaustive]` `Error::Unenforced { label: Option<String>, tier: Option<String>, reason: String }` (or equivalent `detail` field carrying `caps::UNENFORCED`) variant on `moq_relay::auth::Error`, returning `http::StatusCode::FORBIDDEN` and `SessionError::Unauthorized` in the existing `From<&Error>` impls.
- Emit `Error::Unenforced` from `Lease::from_grant` with `grant.label` and `grant.tier` populated.
- Update `Refusals::record_auth` (`rs/moq-relay/src/refusals.rs`) and `From<&auth::Error> for RefusalKind` so `Error::Unenforced` records under the grant's configured tier (`crate::configured_tier(tier)`) and label (`root`), matching how `Error::Refused` attributes refusals.
- Add unit/integration tests covering a WebSocket session (and an uncapped gateway) presenting a capped credential, verifying both the typed error fields and the recorded refusal stats under that credential's label and tier.
- Run `just api-diff --deny` to verify additive-only compatibility.

Public API: additive `#[non_exhaustive]` `moq_relay::auth::Error::Unenforced` variant. Wire: none.

## Related

- [Carry bounded application refusal detail through moq-auth and moq-relay](/quest/0.22.x-later/auth-forbidden-detail.md) - touches the same auth/refusals modules

## Closes

- [#11150](https://github.com/moq-dev/moq/issues/11150)
