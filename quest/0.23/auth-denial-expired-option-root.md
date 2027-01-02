# [XS] Make Denial::Expired::root optional in moq-auth

## Goal

Change `moq_auth::serve::Denial::Expired { root: String }` to `Denial::Expired { root: Option<String> }` (matching sibling `NoAccess`, `TokenLimit`, and `RemoteLimit`), set `root: None` directly for mTLS expiry in `Policy::decide()`, and delete the `if request.tls.is_some() { refusal.root = None; }` edge patch in `handle()` while `version.json` is in `phase = "breaking"` ahead of `0.23.0`.

Non-goals: changing HTTP JSON refusal wire encoding (`Refusal { reason: Expired, root: None }` on mTLS stays identical); modifying JWT claim verification or `moq-auth-rattle` cutover scope.

## Plan

Decided 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ make `Denial::Expired { root: Option<String> }` now while `version.json` is in `phase = "breaking"` instead of leaving a misleading `root: Some("")` for direct Rust callers of `Server::answer()`/`Policy::decide()` patched over at the HTTP edge in [#15189](https://github.com/moq-dev/moq/pull/15189).

### Verified baseline on `main`

- `rs/moq-auth/src/serve.rs:479-483, 500, 549, 1146-1150`: `Denial::Expired` carries `root: String` and sets `root: String::new()` for mTLS expiry (`:549`), so `Denial::body()` (`:500`) emits `Refusal { reason: Expired, root: Some("") }` (indistinguishable from a root-scoped JWT) for Rust callers, while `handle()` patches it with `if request.tls.is_some() { refusal.root = None; }` (`:1148-1150`). Sibling `Denial::NoAccess`, `TokenLimit`, and `RemoteLimit` already use `root: Option<String>`.

### Steps

1. Change `Denial::Expired { root: Option<String> }` in `rs/moq-auth/src/serve.rs` and return `root: None` for mTLS expiry (and `root: Some(root)` for JWT expiry) so `Denial::body()` emits `root: None` natively without any HTTP-edge fixup.
2. Delete the `if request.tls.is_some() { refusal.root = None; }` workaround in `handle()`, and update any workspace callers/tests matching `Denial::Expired`.
3. Add a unit test on `Policy::decide()` / `Denial::body()` directly asserting mTLS expiry produces `Denial::Expired { root: None }` and `Refusal { reason: Reason::Expired, root: None }` without going through HTTP `handle()`.
4. Mark the PR title `!`, record the breaking enum field change in PR `## Impact` for `MIGRATE.md`, and run `just rs fast moq-auth`, `just rs fast moq-relay`, and `just ci`.

Public API: breaking (`moq_auth::serve::Denial::Expired::root` changes from `String` to `Option<String>`). Wire: none.

## Related

- [#15189](https://github.com/moq-dev/moq/pull/15189) - introduced the mTLS `Denial::Expired` edge workaround
- [Graduate rs/moq-auth authorization core to native Rattle](/quest/0.24/moq-auth-rattle/rs-cutover.md) - downstream Rattle cutover inherits the clean `Option<String>` type
