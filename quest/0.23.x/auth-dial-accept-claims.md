# [S] Add directional dial and accept prefix grants to Claims, Scope, and Permissions

## Goal

Add directional `dial` and `accept` bare-prefix grants to `moq_auth::{Claims, Scope, Permissions}` and `serve::Rule`, `@moq/auth` JWT/JWK schemas and authorization, and `moq auth generate`/`sign` (`--dial`, `--accept`), matching [PR #14067](https://github.com/moq-dev/moq/pull/14067)'s `push`/`listen` contract and preserving strict non-implication across all six verbs (`publish`, `subscribe`, `dial`, `accept`, `push`, `listen`). Include shared Rust/JS corpus tests, `moq-auth` -> `moq-relay` end-to-end tests, and `doc/bin/relay/auth.md` updates.

Non-goals:
- `kixel-00` wire compatibility or versioned ALPN fallback with `moq-lite` (already owned by [lite-08-and-defaults](/quest/0.23/kixel-net/lite-08-and-defaults.md)).
- Server-wide `moq auth serve --public-dial`, `--public-accept`, `--mtls-dial`, or `--mtls-accept` CLI flags (same `--mtls-link` trust boundary as [auth-serve-push-listen](/quest/0.23.x/auth-serve-push-listen.md); keep `Rule.{dial, accept}` in config/Rust API only).
- Caller provenance or opaque handshake credentials.
- Re-implementing layers already shipped on `main` (`rs/moq-auth/src/grant.rs:47-59,285-301`, `js/auth/src/contract.ts:400-401,443,474-476,545-554`, `rs/moq-relay/src/auth.rs:380-459,828-853`, `rs/moq-relay/src/auth/refresh.rs:249-250,483-485`, and `rs/moq-relay/src/kixel.rs:443`).

## Plan

Decided 2026-12-28 (maintainer, `/quest-import` triage of [#14847](https://github.com/moq-dev/moq/issues/14847)): ✅ plan as an `[S]` additive quest in `0.23.x` matching `#14067`'s `push`/`listen` contract across `moq_auth::{Claims, Scope, Permissions, wire, serve::Rule}`, `@moq/auth`, and `moq auth generate`/`sign` (`--dial`, `--accept`), with no server-wide `moq auth serve` CLI flags (rejected: placing in `0.23.0`; adding server-wide `moq auth serve` CLI flags; closing).

Steps:

- **Rust `moq-auth` claims, scope, permissions, and wire (`rs/moq-auth/src/claims.rs`, `rs/moq-auth/src/wire.rs`, `rs/moq-auth/src/error.rs`)**:
  - Add `pub dial: Prefixes` and `pub accept: Prefixes` (bare prefix lists, no bitrate cap) plus `with_dial` and `with_accept` builders to `Scope`, `Permissions`, and `Claims` (all already `#[non_exhaustive]`).
  - Update `Scope::validate`, `Claims::validate`, and `bounded(...)` across all six roles (`publish`, `subscribe`, `dial`, `accept`, `push`, `listen`), preserving `MAX_PREFIXES = 1024`, root segment matching, empty-prefix semantics, and wildcard refusal; update the `UselessToken` and `UselessScope` messages in `rs/moq-auth/src/error.rs:89,105` (and the assertion in `rs/moq-auth/src/claims/tests.rs:72`) to list all six roles.
  - Update `Scope::allows` to check `dial` and `accept` independently under rooted paths, `Permissions::is_empty` to include both, and `Claims::authorize` to rebase `dial` and `accept` independently under the requested path with strict non-implication across all six verbs.
  - Extend `wire::Claims` and `wire::Scope` (`#[serde(deny_unknown_fields)]`) with optional `dial: Option<Prefixes>` and `accept: Option<Prefixes>`, omitted when empty on write (`named(...)`), and update `Grants` (`rs/moq-auth/src/wire.rs:107`) to refuse mixing legacy `put`/`get` with `dial`/`accept`.
- **Rust `moq-auth` reference server (`rs/moq-auth/src/serve.rs`)**:
  - Add `pub dial: Option<Prefixes>` and `pub accept: Option<Prefixes>` to `Rule` (`#[non_exhaustive]`, config/Rust API only).
  - Propagate `dial` and `accept` through `decide_root` and `authorize` into `Grant.{dial, accept}` without exposing server-wide `moq auth serve` CLI flags.
  - Enforce the `--mtls-link` trust boundary: a certificate whose resulting grant has empty `publish` and `subscribe` (e.g., `dial`/`accept`-only) takes `link` only from its own per-certificate `rule.link`, never inheriting server-wide `self.mtls_link`, and test this explicitly.
- **JS `@moq/auth` (`js/auth/src/claims.ts`, `js/auth/src/wire.ts`, `js/auth/src/key.ts`, `js/auth/api/index.api.md`)**:
  - Add optional `dial` and `accept` (`PrefixListSchema`, max 1,024 prefixes, no wildcards) to `ScopeWireSchema`, `ScopeSchema`, `Scope`, `ClaimsFieldsSchema`, `ClaimsWireSchema`, `ClaimsSchema`, `Claims`, `Permissions`, `Scope.allows`, and `Claims.authorize`, and update the useless-scope / useless-token error messages (`js/auth/src/claims.ts:80,133`) to list all six roles.
  - Omit empty `dial`/`accept` lists on write (`withoutEmpty`) and refuse mixing legacy `put`/`get` with `dial`/`accept` in `decodeGrants`.
- **CLI (`rs/moq-cli/src/auth.rs`)**:
  - Add repeatable `--dial <PREFIX>` and `--accept <PREFIX>` flags to `moq auth generate` (applying scope whenever any of the six role flags is non-empty) and `moq auth sign` (wired to `Claims::with_dial` / `with_accept`).
  - Do not add server-wide `moq auth serve` `--public-dial`/`--public-accept`/`--mtls-dial`/`--mtls-accept` CLI flags.
- **Tests and docs (`rs/moq-auth/tests/corpus.json`, `rs/moq-auth/src/corpus.rs`, `js/auth/src/corpus.test.ts`, `js/auth/src/interop.test.ts`, `rs/moq-relay`, `doc/bin/relay/auth.md`)**:
  - Extend the shared Rust/JS corpus (`rs/moq-auth/tests/corpus.json`) and interop tests for `dial`-only, `accept`-only, both, neither (refused as useless), root rebasing, scope narrowing (scoped key / auth endpoint cannot widen prefixes), legacy `put`/`get` mixing refusal, and `MAX_PREFIXES` / token byte bounds; replace the existing `dial_is_no_claim` refusal case (`rs/moq-auth/tests/corpus.json:353`) with an accepted case (and keep a separate unknown-field refusal case to prove `deny_unknown_fields` / strict Zod).
  - Add end-to-end `moq-auth` -> `moq-relay` tests covering tunnel-only JWT sessions, media-only tokens refused tunnel dial/accept, live token renewal/revocation, and `serve::Rule.{dial, accept}` admission.
  - Update `doc/bin/relay/auth.md` (and `rs/moq-auth/README.md` / `js/auth/README.md`) documenting `dial` and `accept` claims, key scopes, `--dial`/`--accept` CLI flags, and wire rollout (empty lists omitted on write; older verifiers with `deny_unknown_fields` / strict Zod refuse tokens or scopes naming `dial`/`accept`, while tokens without them remain compatible).
  - Run `just rs fast moq-auth`, `just rs fast moq-cli`, `just rs fast moq-relay`, `bun run --cwd js/auth check`, `bun run --cwd doc check`, and `quest gate just ci`.

Public API: additive (`dial`/`accept` fields and builders on `#[non_exhaustive]` `moq_auth::{Claims, Scope, Permissions, serve::Rule}`, optional `dial`/`accept` on `@moq/auth` `Claims`/`Scope`/`Permissions`, and `--dial`/`--accept` on `moq auth generate`/`sign`; no `moq auth serve` CLI flags). Wire: additive optional JWT/JWK claims (omitted when empty; older verifiers reject tokens/scopes naming `dial`/`accept` via `deny_unknown_fields` / strict Zod).

## Closes

- [#14847](https://github.com/moq-dev/moq/issues/14847)

## Related

- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - owns `kixel-00` wire compatibility and versioned ALPN fallback
- [Add moq auth serve push/listen flags and --mtls-link guard](/quest/0.23.x/auth-serve-push-listen.md) - shares the `--mtls-link` trust boundary for server-wide `moq auth serve` flags
- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - ensures the `0.24` Rattle cutover covers all six verbs (`publish`, `subscribe`, `dial`, `accept`, `push`, `listen`)
