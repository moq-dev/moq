# [S] Revert #14431 (moq auth serve push/listen flags) and add fail-closed cert revocation

## Goal

Revert `#14431` (`fcef7535ab`, adding `--public-push`, `--public-listen`, `--mtls-push`, and `--mtls-listen` CLI flags and `[public]`/`[mtls]` `push`/`listen` TOML keys to `moq auth serve`) before the next `release` cut so unpublished `kixel-00-wip` push/listen auth flags wait for `0.23`, and fix the latent fail-open mTLS certificate revocation hazard in `moq-auth::serve` by adding an explicit fail-closed `revoked = true` option on certificate rules that rejects the certificate before inheriting any `[mtls]` defaults.

Non-goals: implementing `kixel-00-wip` push/listen flags or relaxing `--mtls-link` in `0.22` (moved to `/quest/0.23/auth-serve-push-listen-and-relay-kixel-api.md`), or reverting `#14390` (`kixel-00-wip` publisher metadata behind `_kixel`) or `#14510` (publisher-cap grant recheck).

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14431`, fold `quest/0.22.x/auth-serve-mtls-link-push-guard.md` into `0.23`, and add fail-closed mTLS certificate revocation in `0/` ahead of the next cut (rejected: keeping `#14431` in `0.22`). `#14431` is unreleased (`main`-only), so reverting removes no shipped CLI flags or TOML settings.

Verified state on `main`:

- `rs/moq-auth/src/serve.rs:422-432`: `Policy::decide_root` models revocation only by setting `publish = []` and `subscribe = []` on a certificate rule so `rules.is_empty()` returns `Denial::NoMtlsGrant`. Any role omitted from the rule inherits `[mtls]` server-wide defaults (`rule.push.unwrap_or_else(|| self.mtls.push.clone())`, `rule.link.map_or(self.mtls_link, Into::into)`), so adding a new server-wide role in a future release silently resurrects every certificate revoked under the old recipe.
- `rs/moq-cli/src/auth.rs:581-609` and `doc/bin/relay/auth.md`: `#14431` bound the four push/listen flags and updated `doc/bin/relay/auth.md`; `#14510` (`42e598355f`) and `#14390` (`1b22f1a77c`) subsequently edited `doc/bin/relay/auth.md` in adjacent sections.

Steps:

1. **Revert `fcef7535ab` (`#14431`) cleanly**:
   - Remove `--public-push`, `--public-listen`, `--mtls-push`, `--mtls-listen` and `[public]`/`[mtls]` `push`/`listen` TOML bindings from `rs/moq-cli/src/auth.rs` and its tests.
   - Revert `#14431`'s edits in `doc/bin/relay/auth.md` while preserving `#14390` and `#14510`'s later edits.
2. **Add fail-closed mTLS certificate revocation (`rs/moq-auth/src/serve.rs`, `rs/moq-cli/src/auth.rs`, `doc/bin/relay/auth.md`)**:
   - Add an additive `#[serde(default)] pub revoked: bool` (with `Rule::revoked()` constructor / builder) to `moq_auth::serve::Rule` (`#[non_exhaustive]` or TOML-deserialized config; verify `just api-diff --deny` against `origin/release`).
   - In `Policy::decide_root` / `Policy::rule` (`rs/moq-auth/src/serve.rs:422, 459-476`), scan **every** certificate in the presented chain (`peer.chain`, falling back to `&peer.fingerprint`) for a matching `revoked = true` rule *before* selecting the nearest rule, failing closed with `Denial::Revoked` (HTTP 403) before inheriting any `[mtls]` defaults. This ensures revoking an issuing intermediate or root CA denies even leaves that have their own scoped rule.
   - Update `doc/bin/relay/auth.md`'s certificate revocation example to use `revoked = true` (noting that `publish = []` / `subscribe = []` continues to work for existing configs with no other roles, while `revoked = true` is always fail-closed across the full presented chain regardless of `[mtls]` defaults).
   - Add unit tests in `rs/moq-auth/src/serve.rs` and `rs/moq-cli/src/auth.rs` proving: (a) a `revoked = true` leaf rule denies access even when server-wide `mtls` publish, subscribe, push, listen, and `mtls_link = Peer` are all set, and (b) a `revoked = true` intermediate/root rule denies a leaf even when that leaf has its own non-revoked scoped rule (`publish = ["affiliate-a"]`).

Validation:

- Run `just rs fast moq-auth`, `just rs fast moq-cli`, `bun run --cwd doc check`, `just api-diff --deny --changed=origin/main`, and `quest gate just ci`.

Public API: removes unreleased `main`-only CLI/TOML flags from `#14431` and adds additive `revoked: bool` on `moq_auth::serve::Rule` (patch-safe against `origin/release`). Wire: none.

## Related

- [Design moq auth serve push/listen flags and relay Kixel embedder API in 0.23](/quest/0.23/auth-serve-push-listen-and-relay-kixel-api.md) - `0.23` successor for `#14431` and `#14435`
