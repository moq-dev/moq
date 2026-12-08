# [M] Carry bounded application refusal detail through moq-auth and moq-relay

## Goal

Add an optional validated `detail` field (`[a-z0-9_-]{1,32}`) to `moq-auth` refusals (Rust, `@moq/auth`, and revalidation leases) and an embedder callback hook in `moq-relay` to map recognized details to `moq_net::SessionError::App(u16)` while keeping unknown or invalid details as `Forbidden` and relay `RefusalKind` metrics bounded, without adding free-form prose or changing HTTP/WebSocket refusal formatting.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11075](https://github.com/moq-dev/moq/issues/11075) (follow-up to merged [moq-dev/moq#11039](https://github.com/moq-dev/moq/pull/11039)). Placed in `0.22.x-later` as a Wave 2 additive auth/relay API (Cross-Package Sync across `rs/moq-auth` and `js/auth`).

Decided 2026-12-07 (maintainer, `/quest-import` of [#11075](https://github.com/moq-dev/moq/issues/11075)):
- ✅ Add optional `detail` validated as `[a-z0-9_-]{1,32}` (dropping invalid/unknown values while keeping `reason: forbidden`) on `Refusal` / `RefusalSchema`, carry it additively on `lease::Event::End` without breaking existing `lease::Reason::Forbidden` serialization, and add an embedder callback (`detail -> Option<u16>`) in `moq-relay` mapping recognized reasons to `moq_net::SessionError::App(u16)` only (rejected: also mapping HTTP/WebSocket refusal response bodies).

Verified state on `main`:
- `rs/moq-auth/src/refusal.rs:10-21, 45-62`: `Refusal` is `#[non_exhaustive]`; `Reason` is a closed enum (`Forbidden`, `Expired`, `Malformed`, `Refused`).
- `js/auth/src/contract.ts:318-325`: `RefusalSchema` uses non-strict `z.object(...)`, so an optional `detail` field is additive and backward-compatible with older decoders.
- `rs/moq-auth/src/lease.rs:24-48` & `client.rs:559`: `Event::End` serializes `lease::Reason` as a single string and discards any refusal detail on revalidation.
- `rs/moq-relay/src/auth.rs:243-258, 678-684`: `From<&auth::Error> for SessionError` hardcodes `SessionError::Unauthorized`, while `rs/moq-net/src/error.rs:58-60` already supports `SessionError::App(u16)`.
- `rs/moq-relay/src/refusals.rs:10-24`: `RefusalKind` stays closed so Prometheus metric cardinality remains bounded.

Implementation guidance:
- Add `detail: Option<String>` (or a validated newtype / helper enforcing `[a-z0-9_-]{1,32}`) to `moq_auth::Refusal` and `js/auth`'s `RefusalSchema`; on parse, drop invalid values rather than failing refusal decoding so `reason: forbidden` is always preserved.
- Propagate `detail` additively through `moq_auth::lease::Event::End` (keeping existing `reason: "forbidden"` wire serialization unchanged) and through `moq_auth::Client` revalidation refusals.
- Add an embedder mapping hook in `moq-relay` (`detail -> Option<u16>`) invoked on `Forbidden` refusals (both initial admission and revalidation) to produce `moq_net::SessionError::App(code)` when matched, falling back to `SessionError::Unauthorized` otherwise and never adding `detail` as a metric label.
- Update Rust and JS tests (and `just api-diff --deny` to confirm additive-only).

Public API: additive `detail` field on `moq-auth` / `@moq/auth` refusals and lease end events, plus additive embedder mapping hook on `moq-relay`. Wire: none (`SessionError::App(u16)` already exists on the wire).

## Closes

- [#11075](https://github.com/moq-dev/moq/issues/11075)
