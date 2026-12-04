# [S] Nest the hidden-path grant restriction under publish access

## Goal

The auth server's grant names the hidden-path restriction under the role it restricts: `exclude_hidden` moves from the top level of `Grant` into the publish access, typed as `Prefixes`, in Rust (`moq-auth`) and JS (`@moq/auth` `GrantSchema`), before 0.22 ships it. A Rust `Grant` built in process with `foo/**` then behaves the same as one read from the wire.

## Plan

Decided 2026-12-03 (maintainer, 0.22 API review https://github.com/moq-dev/moq/pull/10380, decision 3): ✅ nest `Grant.exclude_hidden` under the publish access, typed as `Prefixes` (rejected: keeping it top-level with only the type fixed; keeping it as `Vec<String>`).

- Today [`Grant.exclude_hidden: Vec<String>`](/rs/moq-auth/src/grant.rs) sits beside `publish`/`subscribe`; the wire reader (`rs/moq-auth/src/wire.rs`) normalizes `foo/**`, but an in-process `Grant` skips that, so the relay refuses it.
- Put it on the publish side's `Access` (`rs/moq-auth/src/access.rs`), written in the `{path, rate}` object form. A subscribe-side value has no meaning yet: refuse it at the boundary rather than ignore it, leaving room for a subscribe rule later.
- Update the relay callers (`rs/moq-relay/src/auth.rs`, `auth/refresh.rs`, `cluster.rs`), `js/auth/src/contract.ts`, the auth doc (`doc/bin/relay/auth.md`), and tests on both sides.

Public API: breaking, unreleased (`Grant` and the grant JSON are new since 0.21), so no migration note beyond the Impact line. Sync: Rust `moq-auth` and JS `@moq/auth` in one PR. No FFI or binding exposes it.
