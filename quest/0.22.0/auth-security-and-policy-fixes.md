# [S] Fix moq-auth mount escape, Server::update policy wipe, expired mTLS slots, and JS auth parity

## Goal

Fix the verified security, policy-reload, session-accounting, and Rust/JS parity bugs in `rs/moq-auth` and `js/auth` ahead of `0.23.0`:

1. **Fixed-grant mount escape on overlong subpath (`rs/moq-auth/src/guard.rs:555-566`):** In `rebase_fixed`, distinguish `path.strip_prefix(&at) == None` (ancestor path; keep `target`) from `Some(below)` where `target.join(&below)` fails (`Err` -> return `Err(Denied::bad_request(...))`), never silently falling back to the parent mount root `target` at prefix `""`.
2. **`Server::update` overwriting working policy on invalid keys (`rs/moq-auth/src/serve.rs:953-962`):** Propagate `Self::validate_keys(&policy)?;` (matching `Server::new` and `update`'s own doc contract) so a transient/malformed key file never replaces the active policy or wipes its `KeyCache`.
3. **Expired mTLS certificates admitted & leaking `Limits::remote` slots (`rs/moq-auth/src/serve.rs:550-585, 1054-1064`):** Reject `peer.expires <= Some(kio::clock::wall())` inside `Policy::decide_root` before `sessions.connect(...)` consumes a `Limits::remote` slot.
4. **`Grant.mounts` bounds & duplicate-key protection (`rs/moq-auth/src/wire.rs:348`, `js/auth/src/contract.ts:405`):** Enforce a documented cardinality cap on `mounts` in both Rust and JS, use `MapPreventDuplicates` in Rust (matching `Metadata`), and replace `z.record(...)` in `js/auth/src/contract.ts:405` with a custom object schema so `"__proto__"` keys are preserved/validated consistently instead of silently dropped.
5. **JS `SigningKey.withScope` & JWT protected-header parity (`js/auth/src/key.ts:418-423, 482-486`, `js/auth/src/set.ts:69-75`):** Reject/forbid `withScope(undefined)` stripping an existing scope, validate scope roots with `Path.signable` (matching Rust `key.rs:601`), decode JWT protected headers with duplicate-key-rejecting `Json.parse`, and check `kid`/`alg` before invoking `jose.compactVerify`.

Non-goals: changing `@moq/auth`'s `GrantSchema` expiry acceptance (tracked in `#13835`); graduating `moq-auth` to Rattle (tracked in [moq-auth-rattle](/quest/0.24/moq-auth-rattle/README.md)); breaking published `0.22` public APIs (keep `withScope`'s TypeScript signature compatible if needed, throwing on `undefined` when clearing an existing scope or narrowing safely in `0.22.0`).

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ fix these verified `moq-auth` and `@moq/auth` security, reload, and parity bugs in `0.22.0` ahead of `0.23.0`.

### Steps

1. **`rs/moq-auth/src/guard.rs` (`rebase_fixed`):**
   - Replace `.and_then(|below| target.join(&below).ok()).unwrap_or(target)` with an explicit `match path.strip_prefix(&at)` returning `Err(Denied::bad_request("fixed grant mount target exceeds path limit"))` when `target.join(&below)` fails.
   - Add a property/unit test verifying that for every valid fixed grant and request path, every rebased mount `(at', target')` resolves strictly inside the original mount target subtree or returns `Err`.
2. **`rs/moq-auth/src/serve.rs` (`Server::update` and `Policy::decide_root`):**
   - Return `Self::validate_keys(&policy)?;` in `Server::update` before swapping `*self.policy.write()`.
   - Reject `peer.expires.is_some_and(|exp| exp <= kio::clock::wall())` in `Policy::decide_root` before `sessions.connect(...)`.
   - Add unit tests confirming: (a) `Server::update` with a missing/malformed key file returns `Err` and continues verifying tokens using the previous policy and `KeyCache`; (b) an already-expired mTLS `Peer` is rejected without consuming a `Limits::remote` slot.
3. **`rs/moq-auth/src/wire.rs` & `js/auth/src/{contract,key,set}.ts`:**
   - Bound `mounts` entry count in both Rust (`Grant::validate`) and JS (`GrantWireSchema`), switch `wire::Grant.mounts` to `MapPreventDuplicates`, and switch `GrantWireSchema.mounts` from `z.record` to a `z.custom` object check preserving `"__proto__"` (matching `MetadataSchema` at `contract.ts:154`).
   - In `js/auth/src/key.ts`, validate scope with `Path.signable` in `withScope` and refuse stripping an existing scope via `undefined`; decode the JWT protected header via `Json.parse` (rejecting duplicate keys) and verify `kid`/`alg` before running `jose.compactVerify`.
   - Add Rust and JS unit tests (including a shared edge-case corpus for `"__proto__"` mounts, duplicate mount/header keys, over-cap mounts, and `withScope`).
4. **Verify:** Run `just rs fast moq-auth`, `just js fast auth`, `just api-diff --deny`, and `just check`.

Public API: none (validation tightening and bug fixes only). Wire: none.

## Related

- [Graduate moq-auth into a proven Rattle crate and replace hand-written Rust and JS](/quest/0.24/moq-auth-rattle/README.md) - ensure `rebase_fixed` containment, `mounts` bounds, and header validation carry into the Rattle port
