# [S] Add push and listen prefix grants across kixel-net, moq-auth, and @moq/auth

## Goal

`drafts/draft-lcurley-kixel.md`, `rs/kixel-net`, `rs/moq-auth`, and `js/auth` (`@moq/auth`) add dedicated, isolated `push` and `listen` bare-prefix grants (`Grant`, JWT `Claims`, `Scope`, `Permissions`, `kixel-00-wip` `AUTH_OK`, and `Service::MoqPush` service registration) so untrusted producers can push N:1 MoQ tracks without receiving `ANNOUNCE` (`publish`) or `LISTEN` (`listen`) claim authority, strictly additively while `version.json` sets `phase = "additive"`. Non-goals: `PUBLISH`/`LISTEN` track framing or relay forwarding (owned by [kixel-moq-push.md](/quest/0.22.x/kixel-moq-push.md)), bundling `dial`/`accept` JWT parity, or changing default `moq-relay` behavior.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` for [moq-publish.md](/quest/0.23/moq-publish.md)):
- ✅ Add distinct `push` (send `PUBLISH`, watch covering `LISTEN` claims) and `listen` (install `LISTEN` claims, receive pushed tracks) prefix grants across `kixel-net`, `moq-auth` (`Grant` + JWT `Claims`/`Scope`/`Permissions`), and `@moq/auth` so untrusted viewers and clients can push without gaining `ANNOUNCE` or `LISTEN` mesh-claim DoS authority (rejected: reusing `publish`/`subscribe` grants; `Grant`-only without JWT `Claims`/`Scope`; bundling `dial`/`accept` JWT parity into this work).

Decided 2026-12-25 (maintainer):
- ✅ Split `push`/`listen` grants and the `kixel-00-wip` N:1 anycast Rust MVP into `0.22.x` behind default-off `[kixel]` (mirroring `dial`/`accept` in [moq-dev/moq#12842](https://github.com/moq-dev/moq/pull/12842), `Service::Stream` in [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303), and `Service::Moq` in [moq-dev/moq#13471](https://github.com/moq-dev/moq/pull/13471)), since `kixel-net` is exempt in `version.json`, `kixel-00-wip` is unpublished, and `moq-auth`/`@moq/auth` grant and claim structs/schemas are `#[non_exhaustive]` / optional-field additive (rejected: holding all `push`/`listen` grants until `0.23`).

Steps:
- Update `drafts/draft-lcurley-kixel.md`:
  - Register the isolated push service (`MoQ Push`, stream/datagram range `0x30`–`0x3F`, service number `0x30`) in the Services table and map its Grants row to `Listen` (to claim `LISTEN` prefixes) and `Push` (to be told of covering `LISTEN` claims and open `PUBLISH` streams), strictly isolated from `Publish`/`Subscribe` and `Dial`/`Accept`.
  - Add `Push Count (i)` / `Push Prefix (s) ...` and `Listen Count (i)` / `Listen Prefix (s) ...` bare-prefix lists to `AUTH_OK` on unpublished `kixel-00-wip`.
- Update `rs/kixel-net`:
  - Add `push: Prefixes` and `listen: Prefixes` (with `with_push`, `with_listen`, `Grant::all`, `Grant::union`, and `Grant::intersect`) to `kixel_net::auth::Grant` (`rs/kixel-net/src/auth.rs`).
  - Extend `AuthReply::Ok` (`rs/kixel-net/src/wire/auth.rs`) and link auth plumbing (`rs/kixel-net/src/link/auth.rs`) to encode and decode `push` and `listen`.
  - Add `Service::MoqPush` (`0x30..=0x3f`, `claims -> &grant.listen`, `requests -> &grant.push`) to `Service` and `Service::ALL` in `rs/kixel-net/src/link/service.rs`, verifying Route Stream claim/watch/routing enforcement isolates `push`/`listen` from `publish`/`subscribe` and `dial`/`accept`.
- Update `rs/moq-auth` and `js/auth` (`@moq/auth`) together in the same PR (Cross-Package Sync):
  - Add additive bare-prefix `push` and `listen` fields (omitted on wire when empty; rejecting `**`/`*` wildcards and rate caps just like `dial`/`accept`) to `moq_auth::Grant`, `Claims`, `Scope`, and `Permissions` (`rs/moq-auth/src/{grant,claims,wire}.rs`) and their `@moq/auth` counterparts (`js/auth/src/{contract,claims,wire}.ts`, regenerating `js/auth/api/index.api.md`). Keep `Permissions.push` and `Permissions.listen` optional (`push?: Prefixes; listen?: Prefixes`) on `@moq/auth`'s exported `Permissions` interface during `phase = "additive"` (populated by `Claims.authorize`) so `just api-diff --deny` accepts it for callers constructing `Permissions` literals.
  - Update `Grant::validate`, `Claims::validate`, `Scope::validate`, `Scope::allows`, `Claims::authorize`, and `Permissions::is_empty` (and their JS mirrors) so `push`-only or `listen`-only grants, tokens, and scopes are valid and never imply `publish`/`subscribe` or `dial`/`accept`, and enforce the 1,024-prefix per-field bound.
  - Wire `permissions.push` and `permissions.listen` through `Policy::decide_root` (and `Rule`/mTLS/public authorization in `rs/moq-auth/src/serve.rs`) onto the returned `Grant`, and add additive `--push` / `--listen` flags to `moq auth sign` / `moq auth generate` (`rs/moq-cli/src/auth.rs`) so JWT `push`/`listen` tokens work end-to-end through `moq auth serve`.
  - Add shared Rust/JS test vectors to `rs/moq-auth/tests/corpus.json` (positive `push`-only, `listen`-only, combined 6-verb grants/claims/scopes, plus negative empty/null/wildcard/capped cases) and extend `js/auth/src/{contract,claims,interop}.test.ts`, `rs/moq-auth/src/serve.rs` tests, and `rs/kixel-net/tests/link/auth.rs`.
- Run `just check`, `just drafts check`, and `just api-diff --deny --changed=origin/main`.

Public API: additive `push` and `listen` fields/builders on `kixel_net::auth::Grant`, `kixel_net::link::Service::MoqPush`, and `moq_auth` / `@moq/auth` `Grant`, `Claims`, `Scope`, and `Permissions`. Wire: `Push`/`Listen` prefix lists in unpublished `kixel-00-wip` `AUTH_OK` and service `0x30` (`0x30`–`0x3F`), plus optional `push`/`listen` JSON fields in `moq-auth` grants, JWT claims, and JWK scopes (omitted when empty so older relays/verifiers stay unaffected).

## Related

- [Add N:1 anycast Service::MoqPush (LISTEN/PUBLISH) to kixel-00-wip, moq-net, and opt-in moq-relay](/quest/0.22.x/kixel-moq-push.md) - builds the `kixel-00-wip` N:1 push service on these grants
- [Add N:1 anycast MoQ PUBLISH to moq-lite-08-wip, JS, and IETF moq-transport](/quest/0.23/moq-publish.md) - extends N:1 push to `moq-lite-08-wip`, JS, and IETF `moq-transport` in `0.23`
