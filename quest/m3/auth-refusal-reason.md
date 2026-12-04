# [S] moq-auth keeps forbidden apart from refused, on admission and on re-check

## Goal

A caller of `moq_auth::client` can tell "no valid credential" from "a valid credential that
does not reach this path", both when admitting a session and when a re-check ends it, against
`moq auth serve` and against any auth server answering the contract with a plain 401 or 403.

## Plan

Decided 2026-12-04 (maintainer, `/quest-import`): ✅ map the HTTP status onto the existing
`refusal::Reason`: a 403 without a JSON `reason` reads as `Forbidden`, a 401 without one as
`Refused`, an empty grant (`Error::UselessGrant` in `admit`) as `Forbidden`, and the lease
driver carries a re-check's `forbidden` through a new `lease::Reason::Forbidden` variant
(`lease::Reason` is `#[non_exhaustive]`, so it is additive) instead of folding it into
`Refused` (rejected: keeping the HTTP status on `Refusal` and making `lease::Reason::Refused`
carry the `Refusal`, a breaking change that would block the cut).

Where: `Http::request` (`rs/moq-auth/src/client.rs`, the `UNAUTHORIZED || FORBIDDEN`
branch), `admit`, and the lease driver's revalidation mapping. Update the test that asserts
401 and 403 are the same refusal, and every caller that maps `lease::Reason` to a session
close (relay, CLI listeners) so a forbidden re-check closes as forbidden. JS `@moq/auth` has
no HTTP client, so nothing mirrors there.

Public API: additive (`lease::Reason::Forbidden`). Wire: none.

## Closes

- [#10596](https://github.com/moq-dev/moq/issues/10596)

## Related

- [Expose per-token live grants and peer verdicts](/quest/m3/net-token-verdicts.md) - revalidation verdicts in moq-net
