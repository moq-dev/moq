# [S] Nest the hidden-path grant restriction under publish access

## Goal

The auth server's grant names the hidden-path restriction under the role it restricts: `exclude_hidden` moves from the top level of `Grant` into the publish access, typed as `Prefixes`, in Rust (`moq-auth`) and JS (`@moq/auth` `GrantSchema`), before 0.22 ships it. A Rust `Grant` built in process with `foo/**` then behaves the same as one read from the wire.

## Plan

Decided 2026-12-03 (maintainer, 0.22 API review https://github.com/moq-dev/moq/pull/10380, decision 3): ✅ nest `Grant.exclude_hidden` under the publish access, typed as `Prefixes` (rejected: keeping it top-level with only the type fixed; keeping it as `Vec<String>`).

- Today [`Grant.exclude_hidden: Vec<String>`](/rs/moq-auth/src/grant.rs) sits beside `publish`/`subscribe`; the wire reader (`rs/moq-auth/src/wire.rs`) normalizes `foo/**`, but an in-process `Grant` skips that, so the relay refuses it.
- Put it on a grant-only publish type (for example `Grant.publish: Publish { access, exclude_hidden }`), not on the shared `Access` (`rs/moq-auth/src/access.rs`): `Access` is also the JWT `Claims` publish/subscribe codec (`rs/moq-auth/src/claims.rs`), and the relay applies no hidden exclusion on the token path, so a token carrying it would look restrictive while admitting hidden publishes. Token claims stay unchanged. The subscribe side gains nothing until a subscribe rule exists.
- Keep the wire backwards compatible during rollouts: an uncapped publish without exclusions keeps the plain prefix-list form `moq-auth` 0.2 relays read; only a grant naming exclusions (or a rate) uses the object form, which an auth server sends only to a relay whose `Request::relay` says it reads it.
- Update the relay callers (`rs/moq-relay/src/auth.rs`, `auth/refresh.rs`, `cluster.rs`), `js/auth/src/contract.ts`, `rs/moq-auth/AGENTS.md`, the shared corpus (`rs/moq-auth/tests/corpus.json`, replayed by `js/auth/src/corpus.test.ts`), `migrate-0.22/runtime-auth-stats.md` (the grant field list and the nested form), the auth doc (`doc/bin/relay/auth.md`), and tests on both sides.

Public API: breaking, unreleased (`Grant` and the grant JSON are new since 0.21), so no migration note beyond the Impact line. Sync: Rust `moq-auth` and JS `@moq/auth` in one PR. No FFI or binding exposes it.
