# [M] Fix moq-auth, @moq/auth, moq-stats, and @moq/stats breaking APIs

## Goal

`moq-auth`/`@moq/auth` and `moq-stats`/`@moq/stats` ship clean, non-panicking, cross-language consistent APIs before `0.22.0` (while keeping `@moq/auth`'s temporary `foo/**` rollout alias owned by [grant-alias-delete](/quest/m4/grant-alias-delete.md)).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit):

- ✅ Take all `moq-auth`, `@moq/auth`, `moq-stats`, and `@moq/stats` breaking API changes in `m2`, and non-breaking validation fixes in `m3` (rejected: skipping renames; Drop).
- Non-breaking validation fixes (`Grant::validate` checking `root`/`mounts`, `js/auth` negative duration/timestamp and empty `key_ops`, `js/stats` integer `counter` and `epoch` validation) live in [api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md) and [api-audit-js-fixes](/quest/m3/api-audit-js-fixes.md) in `m3`.

Changes:

1. **`rs/moq-auth` breaking API fixes:**
   - Reshape `Client::attach` (`rs/moq-auth/src/client.rs`) to take `(&self, connection: &Connection, query: Option<String>, token: Option<Token>)` (or a dedicated `Attach` struct) instead of a full `Request` that silently fails when constructed normally.
   - Move `Request::auth: Option<String>` into `Event::Attach { auth: String }` (`rs/moq-auth/src/request.rs`), making invalid `Event::Attach` states unrepresentable and matching JS `RequestSchema` (and include `auth` in `Request`'s `Debug` impl).
   - Reject empty secrets in `serve::Server::with_secret` (`rs/moq-auth/src/serve.rs`) by returning `Result` or validating at construction.
   - Rename `Key::to_str` / `KeySet::to_str` (`key.rs`, `set.rs`) to explicit `to_json` / `to_base64` / `from_json` / `from_base64` (today `Key::to_str` returns base64url while `KeySet::to_str` returns JSON).
   - Remove dead `RsaAdditionalPrime` (`rs/moq-auth/src/key.rs`), implement `FromStr` and `as_str(&self) -> &str` on `KeyId` and `TokenId`, add `with_not_before` + `PartialEq, Eq` on `Claims`, and derive `Debug` on `KeySet`.
2. **`js/auth` parity and CLI alignment:**
   - Make `Key.generate(alg, kid?)` (`js/auth/src/key.ts`) leave `kid` undefined when omitted, matching Rust `Key::generate(alg, None)`.
   - Type `Key.sign(key, claims)` (`js/auth/src/key.ts`) with `z.input<typeof ClaimsFieldsSchema>` (`ClaimsInput`) so defaulted `root` is optional.
   - Normalize legacy `Grant.peer: true` into `link: "peer"` in `GrantSchema` (`js/auth/src/contract.ts`) and drop `peer` from the parsed `Grant` type (matching Rust).
   - Stop exporting internal helpers `prefixes()` and `ClaimsFieldsSchema` from `js/auth` root, align `js/auth` CLI `generate` / `verify` output formats with `moq auth`, and read `package.json` version instead of hardcoded `"0.1.0"` (`js/auth/src/cli.ts`).
3. **`rs/moq-stats` breaking API fixes:**
   - Change `produce::Config::prefix` (`rs/moq-stats/src/produce.rs`) from `moq_net::Path` to `moq_net::Prefix` (eliminating the `.expect()` panic in `Producer::new`), and derive `Debug` on `produce::Config`.
   - Drop empty `consume::Config` from `consume::Consumer::new` (matching JS `new Consumer(broadcast)`), replace allocating `totals_track() -> String` with a `const` / `&'static str`, and expose `consume::Consumer::bucket` publicly (matching JS `Consumer.bucket`).

Public API: breaking in `moq-auth`, `@moq/auth`, and `moq-stats`. Wire: none.

## Related

- [Grants stop spelling prefixes as subtree patterns](/quest/m4/grant-alias-delete.md) - owns removing `@moq/auth`'s temporary `foo/**` rollout alias in `0.23+`
- [Non-breaking Rust and FFI fixes from the pre-0.22 API audit](/quest/m3/api-audit-rust-and-ffi-fixes.md) - `Grant::validate` `root`/`mounts` checks
- [Non-breaking JS fixes from the pre-0.22 API audit](/quest/m3/api-audit-js-fixes.md) - `js/auth` and `js/stats` validation fixes
