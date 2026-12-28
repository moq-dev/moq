# [M] Split moq-auth Key into SigningKey / VerifyingKey / VerifyingSet, fold Request::detail into Event::End, and pre-validate serve keys

## Goal

Eliminate key-direction misuse, auth-event desync, and silent bad-key-file swallowing in `rs/moq-auth` and `js/auth` (`@moq/auth`) in `0.23.0`:

1. **Split `Key` / `KeySet` into `SigningKey` vs `VerifyingKey` / `VerifyingSet`**: delete untyped `moq_auth::Key` (keeping `Jwk` as the serialization/CLI DTO) so passing a public key where signing is expected is a compile error instead of a runtime `KeyError::InvalidKey` / `NoSigningKey`. Provide `Jwk::into_signing() -> Result<SigningKey>`, `Jwk::into_verifying() -> Result<VerifyingKey>`, `SigningKey::verifying(&self) -> Result<VerifyingKey>`, and `VerifyingSet` (replacing `KeySet` for verification), mirrored in `js/auth` (`@moq/auth`).
2. **Fold `Request::detail` into `Event::End`**: move `Request::detail: Option<refusal::Detail>` inside `Event::End` so `Connect`, `Attach`, and `Revalidate` can never carry a meaningless `detail` (matching `js/auth`'s `RequestSchema`), keeping the top-level HTTP JSON wire format 100% identical via `#[serde(flatten)]`.
3. **Fail loud on bad key files in `moq_auth::serve::Server::new`**: pre-validate configured `--key` / `--key-dir` / `--key-set` files at startup and return a typed `KeyError` (with file path and reason) instead of deferring parse failures to request time and collapsing them into opaque `Denial::UnknownKey`.

Non-goals: changing JWT claims or HTTP auth wire JSON, or graduating `moq_auth`'s pure authorization core to Rattle (tracked in `/quest/0.24/moq-auth-rattle/`).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit) and finalized 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ graduate from a spike into a settled `0.23.0` implementation quest across `rs/moq-auth` and `js/auth` (`@moq/auth`), and fold startup key-file pre-validation in `serve::Server::new` so bad key files (including legacy `/**` scopes when step 2 of [grant-alias-delete](/quest/0.23/grant-alias-delete.md) runs) fail loud with typed `KeyError` rather than masquerading as `Denial::UnknownKey` (rejected: keeping untyped `Key` alongside `SigningKey`/`VerifyingKey`; keeping lazy silent `UnknownKey` swallowing in `serve::Server::new`).

Steps:

1. **Split `Key` / `KeySet` (`rs/moq-auth/src/key.rs`, `rs/moq-auth/src/set.rs`, `rs/moq-auth/src/lib.rs`)**:
   - Keep `Jwk` as the inspect/serialize/CLI DTO (`from_file`, `to_file`, `public()`).
   - Introduce `SigningKey` (validates private or symmetric material + `KeyOperation::Sign` at construction; exposes `sign(&Claims)`, `verifying()`, `kid()`, `scope()`, `to_jwk()`), `VerifyingKey` (validates public or symmetric material + `KeyOperation::Verify`; exposes `verify(&str)`), and `VerifyingSet` (replaces `KeySet` for multi-key verification by `kid`).
   - Keep symmetric HMAC (`HS256`) and multi-key JWKS file loading in `moq-cli` (`moq auth key`, `sign`, `verify`, `serve`) and `moq-relay` ergonomic without boilerplate.
2. **Pre-validate key files in `serve::Server::new` (`rs/moq-auth/src/serve.rs`)**:
   - Validate all configured key files / key dirs / key sets at `Server::new` construction time and return a typed `KeyError` naming the offending path and parse error instead of silently turning unreadable or malformed key files into runtime `Denial::UnknownKey`.
   - On live key-dir reloads, log parse errors with path and reason clearly rather than collapsing them silently.
3. **Fold `Request::detail` into `Event::End` (`rs/moq-auth/src/request.rs`)**:
   - Move `detail: Option<crate::refusal::Detail>` from `Request` into `Event::End { ..., detail }`, keeping `#[serde(default, skip_serializing_if = "Option::is_none")]`.
   - Add round-trip serde tests proving identical JSON wire serialization and deserialization against pre-change `Request` payloads (including older relays omitting `detail`).
4. **Mirror key split in `js/auth` (`js/auth/src/key.ts`, `js/auth/src/set.ts`, `js/auth/src/index.ts`, `js/auth/api/index.api.md`)**:
   - Mirror `SigningKey`, `VerifyingKey`, and `VerifyingSet` (keeping `Jwk` as the schema/serialization DTO) in `@moq/auth`'s WebCrypto layer, updating `js/auth/api/index.api.md` and `js/auth` tests (`key.test.ts`, `set.test.ts`, `interop.test.ts`).
5. **Migrate callers and verify**:
   - Update `moq-relay`, `moq-cli`, `moq-auth` tests, and JS consumers.
   - Mark the PR title with `!`, document every breaking migration under `## Impact` for `MIGRATE.md`, and run `just check` and `just test interop --all`.

Public API: breaking in `moq-auth` and `@moq/auth` (`Key`/`KeySet` replaced by `SigningKey`/`VerifyingKey`/`VerifyingSet` + `Jwk`; `Request::detail` moved into `Event::End` in Rust; `serve::Server::new` fails loud on invalid key files). Wire: none (HTTP JSON unchanged via `#[serde(flatten)]`).

## Related

- [Widen @moq/auth TransportSchema and RefusalSchema and emit limit on outcomes.json in 0.23](/quest/0.23/auth-limit-refusal-023.md) - sibling `0.23` `moq-auth` / `@moq/auth` work
- [Grants stop spelling prefixes as subtree patterns](/quest/0.23/grant-alias-delete.md) - benefits from `serve::Server::new` loud key validation in step 2
- [Graduate moq_auth from rattle2 as native Rattle](/quest/0.24/moq-auth-rattle/README.md) - builds on the settled `0.23` `moq-auth` API
