# [M] Spike: Split moq-auth Key into SigningKey / VerifyingKey / VerifyingSet and fold Request::detail into Event::End

## Goal

Implement as a spike in `0.23` and evaluate after implementation whether two cleanups in `rs/moq-auth` make key-direction misuse and auth-event desync unrepresentable at compile time:

1. **Split `Key` / `KeySet` into `SigningKey` vs `VerifyingKey` / `VerifyingSet`**: delete untyped `moq_auth::Key` (keeping `Jwk` as the serialization/CLI DTO) so loading or passing a public key where signing is expected becomes a compile error instead of a runtime `KeyError::InvalidKey` / `NoSigningKey`. Provide `Jwk::into_signing() -> Result<SigningKey>`, `Jwk::into_verifying() -> Result<VerifyingKey>`, `SigningKey::verifying(&self) -> Result<VerifyingKey>`, and `VerifyingSet` (replacing `KeySet` for verification).
2. **Fold `Request::detail` into `Event::End`**: move `Request::detail: Option<refusal::Detail>` (`rs/moq-auth/src/request.rs:94`) inside `Event::End` so a `Connect`, `Attach`, or `Revalidate` request can never carry a meaningless `detail`. Because `Request::event` uses `#[serde(flatten)]`, the top-level HTTP JSON wire format stays 100% identical for rolling relay/auth-server deploys.

Because this is an **API-shape spike**, build the full change in a draft PR, evaluate the real before/after diff across `moq-auth`, `moq-relay`, `moq-cli`, and tests (checking symmetric HMAC ergonomics and key-rotation flows), and pause for a maintainer keep/revise/drop verdict before merging (never auto-merge).

Non-goals: changing JWT claims or HTTP auth wire JSON, or duplicating `rattle2` graduation of `moq_auth`'s pure authorization core ([moq-dev/moq#13783](https://github.com/moq-dev/moq/issues/13783)).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit):

- ✅ Spike in `0.23`: delete untyped `Key` (keeping `Jwk` -> `SigningKey` / `VerifyingKey` / `VerifyingSet`, with `SigningKey::verifying()`) and fold `Request::detail` into `Event::End` while keeping the top-level JSON wire format identical via `#[serde(flatten)]` (rejected: keeping untyped `Key` alongside `SigningKey`/`VerifyingKey`).
- ✅ Treat this API shape as a spike and evaluate after implementation whether it cleanly simplifies auth callers (including HMAC and keyset rotation) before merging or dropping.

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/rust2-wasm/`, commit only to graduating `auth` to `rattle2` ([moq-dev/moq#13783](https://github.com/moq-dev/moq/issues/13783)), and keep `js/net` and other JS packages hand-written until a measured `rattle2` replacement exists (rejected: replacing all JS protocol packages with `snek js` now; deferring changes until `rattle2`'s WasmGC spike reports). Note that even after `#13783` graduates `js/auth`'s pure decision logic (`claims`, `contract`, `path`, `wire`) to `snek js`, WebCrypto JWT signing/verifying (`js/auth/src/key.ts`, `js/auth/src/set.ts`) remains thin handwritten TypeScript glue, so mirror the `SigningKey` / `VerifyingKey` / `VerifyingSet` split in `js/auth` per `AGENTS.md` Cross-Package Sync. `js/auth`'s `RequestSchema` (`js/auth/src/contract.ts:250-283`) already puts `detail` on the `end` variant (line 279), so folding `Request::detail` into `Event::End` in `rs/moq-auth` brings Rust into line with JS with no JS schema shape change needed.

Steps:

1. **Split `Key` / `KeySet` (`rs/moq-auth/src/key.rs`, `rs/moq-auth/src/set.rs`, `rs/moq-auth/src/lib.rs`)**:
   - Keep `Jwk` as the inspect/serialize/CLI DTO (`from_file`, `to_file`, `public()`).
   - Introduce `SigningKey` (validates private or symmetric material + `KeyOperation::Sign` at construction; exposes `sign(&Claims)`, `verifying()`, `kid()`, `scope()`, `to_jwk()`), `VerifyingKey` (validates public or symmetric material + `KeyOperation::Verify`; exposes `verify(&str)`), and `VerifyingSet` (replaces `KeySet` for multi-key verification by `kid`).
   - Check how key-file generation / rotation in `moq-cli` (`moq auth key`, `moq auth sign`, `moq auth verify`, `moq auth serve`) and `moq-relay` loads a signing key vs a verifying keyset from disk (handling multi-key JSON files cleanly without awkward extra boilerplate).
2. **Fold `Request::detail` into `Event::End` (`rs/moq-auth/src/request.rs`)**:
   - Move `detail: Option<crate::refusal::Detail>` from `Request` into `Event::End { ..., detail }`, keeping `#[serde(default, skip_serializing_if = "Option::is_none")]`.
   - Add a round-trip serde test proving identical JSON wire serialization and deserialization against pre-change `Request` payloads (including older relays omitting `detail`).
3. **Mirror key split in `js/auth` (`js/auth/src/key.ts`, `js/auth/src/set.ts`, `js/auth/src/index.ts`, `js/auth/api/index.api.md`)**:
   - Mirror `SigningKey`, `VerifyingKey`, and `VerifyingSet` (keeping `Jwk` as the schema/serialization DTO) in `@moq/auth`'s WebCrypto glue layer, updating `js/auth/api/index.api.md` and `js/auth` tests (`key.test.ts`, `set.test.ts`, `interop.test.ts`).
4. **Migrate workspace callers (`moq-relay`, `moq-cli`, `moq-auth` tests, and JS consumers) and verify** with `just check`.
5. **Post-implementation evaluation (required before merging)**:
   - Report in the draft PR: net LOC delta, before/after diffs in `moq-relay`, `moq-cli`, and `js/auth` (and note impact on downstreams `moq-dev/studio`, `kixel-ai/code`, `moq-dev/moq.pro`), check whether symmetric HMAC (`HS256`) and multi-key JWKS files stay clean without extra ceremony, and give a per-piece recommendation (key split vs `Event::End` detail).
   - Add a `Maintainer:` decision under PR `## Waiting` (keep all / keep a subset / revise / drop and close). Do not merge until the maintainer signs off on the implemented shape.

Public API: breaking in `moq-auth` and `@moq/auth` (`Key`/`KeySet` replaced by `SigningKey`/`VerifyingKey`/`VerifyingSet` + `Jwk`; `Request::detail` moved into `Event::End` in Rust; spike in `0.23`, evaluated by maintainer before merging or closing). Wire: none (HTTP JSON unchanged via `#[serde(flatten)]`).

## Related

- [moq-dev/moq#13783](https://github.com/moq-dev/moq/issues/13783) - graduates `moq_auth`'s pure authorization core via `rattle2` `snek js` while keeping WebCrypto key glue in `js/auth`

- [auth-ml-dsa](/quest/0.23/auth-ml-dsa.md) - sibling `0.23` `moq-auth` key-type work
- [auth-limit-refusal-023](/quest/0.23/auth-limit-refusal-023.md) - sibling `0.23` `moq-auth` refusal work
