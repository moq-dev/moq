# [S] moq-auth keeps forbidden apart from refused, on admission and on re-check

## Goal

A caller of `moq_auth::client` can tell "no valid credential" from "a valid credential that
does not reach this path", both when admitting a session and when a re-check ends it, against
`moq auth serve` and against any auth server answering the contract with a plain 401 or 403.
The distinction lives in `refusal::Reason`, `lease::Reason`, the auth HTTP `end` report, and
admission refusal stats (the relay's session accounting keeps re-check refusals in one
bucket); MoQ close codes stay `Unauthorized`, since the registry has no forbidden code.

## Plan

Decided 2026-12-04 (maintainer, `/quest-import`): ✅ map the HTTP status onto the existing
`refusal::Reason`: a 403 without a JSON `reason` reads as `Forbidden`, a 401 without one as
`Refused`, an empty grant (`Error::UselessGrant` in `admit`) as `Forbidden`, and the lease
driver carries a re-check's `forbidden` through a new `lease::Reason::Forbidden` variant
(`lease::Reason` is `#[non_exhaustive]`, so it is additive) instead of folding it into
`Refused` (rejected: keeping the HTTP status on `Refusal` and making `lease::Reason::Refused`
carry the `Refusal`, a breaking change that would block the cut).

Where: `Http::request` (`rs/moq-auth/src/client.rs`, the `UNAUTHORIZED || FORBIDDEN`
branch), `ask` (shared by admission and revalidation, which maps an empty grant), moq-relay's
own `UselessGrant` mapping (`rs/moq-relay/src/auth.rs`, so an embedded decider's empty grant
also refuses as `Forbidden`), and the lease driver's revalidation mapping. Have the refusal
produce its `lease::Reason` directly rather than matching on the error inside the revalidation
arm (AGENTS.md: never match on errors). Update the test asserting 401 and 403 are the same
refusal. Relay session and stream closes stay `Unauthorized`.

`lease::Reason` is the `end` reason the relay reports to the auth server, so `forbidden` is a
new value on the auth HTTP contract: document it in `js/auth/src/contract.ts` and add it to
`js/auth/src/interop.test.ts`. JS `@moq/auth` has no HTTP client, so nothing else mirrors.

Public API: additive (`lease::Reason::Forbidden`). Wire: the auth HTTP contract's `end.reason`
gains `forbidden`, which auth servers must accept; MoQ wire unchanged.

## Closes

- [#10596](https://github.com/moq-dev/moq/issues/10596)

## Related

- [The last error-variant matches outside moq-lite stop](/quest/m3/error-matches.md) - rewrites the same revalidation match
- [Expose per-token live grants and peer verdicts](/quest/m3/net-token-verdicts.md) - revalidation verdicts in moq-net
