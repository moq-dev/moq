# [S] Allow push and listen grants to satisfy the moq auth serve --mtls-link guard

## Goal

`moq auth serve` accepts `--mtls-push` or `--mtls-listen` (and their `[mtls]` `push` / `listen` TOML settings) to satisfy the `--mtls-link` guard for Kixel cluster links, while continuing to reject a bare `--mtls-link` (no `publish`, `subscribe`, `push`, `listen`, or certificate rule), preserving publish/subscribe enforcement for ordinary MoQ sessions, documenting the Kixel-link requirement, and testing end-to-end relay admission, least privilege, and revocation.

## Plan

Decided 2026-12-27 (afk-unsure, /quest-afk): Allow `--mtls-push` or `--mtls-listen` (and `[mtls]` `push`/`listen` TOML settings) to satisfy `moq auth serve`'s `--mtls-link` guard: aligns CLI validation with `moq-auth` and `moq-relay` Kixel push/listen admission and revalidation, held for `/quest-back` because relaxing this fail-closed mTLS auth guard widens a trust boundary on relays with Kixel tunnels enabled, where every verified certificate without its own rule becomes a `Role::Mesh` link with peer limits (`rs/moq-relay/src/kixel.rs:395-396`) (alternatives: require explicit per-certificate rules for push/listen-only links; close #14435).

Verified state on `main`:
- `rs/moq-cli/src/auth.rs:581-609`: `MtlsRules` exposes `publish`, `subscribe`, `push`, `listen`, `link`, and `certificates`.
- `rs/moq-cli/src/auth.rs:783-786`: `Serve::policy()` currently rejects `mtls.link.is_some()` whenever `mtls.publish`, `mtls.subscribe`, and `mtls.certificates` are all empty (`"--mtls-link needs --mtls-publish, --mtls-subscribe, or a certificate rule"`), even when `mtls.push` or `mtls.listen` is set.
- `rs/moq-cli/src/auth.rs:1348-1353`: unit tests explicitly assert that `--mtls-link peer --mtls-push a --mtls-listen b` fails.
- `rs/moq-auth/src/claims.rs:160-162`: `Permissions::is_empty()` already treats any of `publish`, `subscribe`, `push`, or `listen` as non-empty.
- `rs/moq-auth/src/serve.rs:422-438`: `Policy::decide_root` already admits mTLS peers with push/listen-only grants and attaches `self.mtls_link`.
- `rs/moq-relay/src/auth.rs:435-442`: `Granted::pushes()` reports `!self.push.is_empty() || !self.listen.is_empty()`.
- `rs/moq-relay/src/cluster/admit.rs:239-242` (`scope_fixed`): admits role-less sessions with `token.pushes() && self.shared.tunnels.is_some()` (provided mounts succeed), while non-link sessions with no publish/subscribe/tunnel grant are refused once the lease is prepared.
- `rs/moq-relay/src/auth/refresh.rs:426-432` (`checked`): revalidation keeps push/listen-only grants alive only when `fresh.pushes() && matches!(self.handle, issue::Handle::Link(_))`, so ordinary MoQ sessions still require `publish`, `subscribe`, or tunnel rights.
- Open PRs `#14442` (`moq_auth::guard`) and `#14439` (embedded relay push/listen) do not touch `rs/moq-cli/src/auth.rs` or `doc/bin/relay/auth.md`.

Steps:

1. **CLI guard, error message, and help text (`rs/moq-cli/src/auth.rs`)**:
   - Update `Serve::policy()` (`rs/moq-cli/src/auth.rs:783-786`) so `mtls.link.is_some()` is allowed when any of `mtls.publish`, `mtls.subscribe`, `mtls.push`, `mtls.listen`, or `mtls.certificates` is non-empty, while continuing to reject a bare `--mtls-link` (with no grants and no certificate rules).
   - Update the bail message to mention `--mtls-push` and `--mtls-listen` alongside `--mtls-publish`, `--mtls-subscribe`, and certificate rules.
   - Update `--mtls-link` help text (`rs/moq-cli/src/auth.rs:600-608`) to note that push/listen-only defaults only admit Kixel links on relays with Kixel tunnels enabled, while reminding operators that `--mtls-link` applies to every verified certificate unless overridden by a certificate rule with `link = "none"`.
2. **Documentation (`doc/bin/relay/auth.md`)**:
   - Document under `### Push rights` / `## mTLS` that `--mtls-push` or `--mtls-listen` (and `[mtls]` `push`/`listen` in TOML) satisfy `--mtls-link` for Kixel links when the relay has Kixel tunnels enabled, while ordinary MoQ sessions still need `publish` or `subscribe` and bare `--mtls-link` remains rejected.
   - Note that when revoking server-wide `push`/`listen` grants in a watched TOML file with `[mtls] link = ...` and no certificate rules, operators must also remove `link` (otherwise the bare-link guard rejects the edit and `reload` keeps the previous valid policy), or revoke individual leaves via a per-certificate rule with `push = []` and `listen = []`.
   - Coordinate with `/quest/0.22.x/kixel-push-metadata.md`: whichever lands second should also update `doc/bin/relay/auth.md` to warn that `link` with `push` trusts the peer on who is pushing (just as `link` with `dial` trusts it on who dialed).
3. **Tests (`rs/moq-cli/src/auth.rs` and `rs/moq-relay/tests/integration/`)**:
   - **CLI guard matrix (`rs/moq-cli/src/auth.rs`)**: replace the old rejection check at `rs/moq-cli/src/auth.rs:1348-1353` with matrix tests covering `--mtls-link peer` (and `upstream`) with:
     - bare `--mtls-link` (rejected with the updated error message),
     - `--mtls-push` only (accepted),
     - `--mtls-listen` only (accepted),
     - both `--mtls-push` and `--mtls-listen` (accepted),
     - neither with a certificate rule (accepted),
     - TOML `[mtls]` `link = "peer"` with `push`/`listen` only (accepted) vs bare `link = "peer"` (rejected),
     - invalid/wildcard prefixes still rejected by `Prefix` parsing,
     - watched-file reload (`an_edit_reloads_the_policy_and_a_bad_one_keeps_the_last`): removing `push`/`listen` while leaving `link = "peer"` keeps the last valid policy, whereas removing `link` too (or adding a leaf rule with `push = []`/`listen = []`) reloads and revokes.
   - **End-to-end relay admission, least privilege, and revocation (`rs/moq-relay/tests/integration/`)**:
     - Run a relay with Kixel tunnels enabled and a cluster mTLS listener backed by `moq_auth::serve::Server` using a `Policy` with `mtls_link = Some(Link::Peer)` and push/listen-only `mtls` grants (no `publish` or `subscribe`).
     - Verify a Kixel link peer presenting a verified certificate is admitted and can push/listen on its granted prefix without being able to publish or subscribe to ordinary MoQ broadcasts.
     - Verify an ordinary MoQ session presenting the same certificate (or a peer connecting to a relay without Kixel tunnels enabled) is refused.
     - Verify revalidation and revocation: clearing `push = []` / `listen = []` in a leaf certificate rule (or clearing the server-wide push/listen grant together with `mtls_link`) causes `auth/refresh.rs` revalidation to drop the live Kixel link session.
4. **Checks**:
   - Run `just rs fast moq-cli`, `just rs fast moq-relay`, `bun run --cwd doc check`, `just check`, `just api-diff --deny --changed=origin/main`, and `quest gate just ci`.

Public API: no Rust library API change; relaxes `moq auth serve`'s `--mtls-link` CLI/TOML guard to accept `--mtls-push` / `--mtls-listen` (`mtls.push` / `mtls.listen`). Wire: none.

## Closes

- [#14435](https://github.com/moq-dev/moq/issues/14435)

## Related

- [#14090](https://github.com/moq-dev/moq/issues/14090) - parent issue that added `--public-push`, `--public-listen`, `--mtls-push`, and `--mtls-listen` to `moq auth serve`
- [#14431](https://github.com/moq-dev/moq/pull/14431) - implemented `#14090` while preserving the publish/subscribe-only `--mtls-link` guard as scoped
