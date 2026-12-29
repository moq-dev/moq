# [S] Stop reading subtree patterns and peer in grants

## Goal

In 0.24, `moq-auth` and `@moq/auth` refuse the `foo/**` and `**` aliases in tokens,
key scopes, and auth server grants. [moq-dev/moq#9251](https://github.com/moq-dev/moq/pull/9251)
introduced the aliases for rolling upgrades. 0.22 wrote them, and 0.23 writes bare
prefixes while reading both spellings. Retire the read only after 0.23 ships.

They also refuse a grant that names `peer`, as any field they do not know, so `link` alone marks
a cluster link. 0.22 auth servers write `peer: true` beside every `link`, and 0.23 reads it
without writing it.

## Plan

Decided 2026-11-20 (maintainer, on moq-dev/moq#9251): ✅ a temporary read alias, with the
write alias releases before 0.22 need to read the same subtrees (rejected: shipping strict and
upgrading an auth server with the relays it answers together).

Decided 2026-12-27 (maintainer, `/quest-plan` audit of `Maintainer:` waits): ✅ delete the
`/**` read alias everywhere in step 2 - including JWK key scopes written by `0.22` and
non-expiring tokens - failing loudly at load with a migration note to edit `foo/**` to `foo`
in the JWK (plain JSON) or regenerate keys and re-mint unbounded tokens before upgrading
(rejected: keeping the `/**` read alias for JWK key scopes alone, which keeps a wildcard
spelling alive indefinitely).

Remove the read alias in `rs/moq-auth/src/wire.rs` and `js/auth/src/wire.ts`, including
its uses in `Scope.allows`, `Key.public`, and the token, scope, and grant schemas.
Update the shared corpus, rate vectors, released-token tests and the wire-compat token
lane (`test/interop/compat/claims.ts`) for a released 0.23 verifier.

Remove the `peer` read alias, marked `TEMPORARY(0.23)`:

- `rs/moq-auth/src/wire.rs`: `Grant::peer` and its match in `TryFrom<Grant>`, plus the alias in
  the `Grant::link` doc and the `peer_is_a_read_only_alias_for_a_link` test in `grant.rs`.
- `js/auth/src/contract.ts`: `peer` in `GrantWireSchema`, its `z.refine`, and its handling in
  `spelled`, then regenerate `js/auth/api`. The parsed `Grant` type already omits it.
- `rs/moq-auth/tests/corpus.json`: `peer` in the grant `fields`, making `link_upstream`,
  `peer_alias`, and `not_a_peer` invalid, with a valid `link: "upstream"` case in their place.

Its migration note: move auth servers to 0.23, or stop writing `peer`, before relays reach 0.24.

Name the replacement prefix in each error. `moq auth sign` caps no lifetime, so the
migration note must cover every token still valid at the upgrade. Re-mint each that
carries the alias and each still-needed token signed by a regenerated key. Editing a key's
scope in place keeps its `kid` and secret, so its bare-prefix tokens stay valid.
`moq auth generate` writes base64url-encoded JSON. Decode the file first, then save
the edited JSON as is, since `Key::from_str` reads both formats.

Check that `moq auth serve` validates configured `--key`, `--key-dir`, and `--key-set`
files at startup or logs the parse error with the file path and refused `/**` scope.
Add a test with a legacy `foo/**` key file to ensure operators see the error even if
`Format::Key::parse` still maps key parse failures to `Denial::UnknownKey`.
Delete this quest.

`Prefix` (in `moq-net` and `@moq/net` since
[moq-dev/moq#9800](https://github.com/moq-dev/moq/pull/9800)) refuses any `*` so a pattern
written where a prefix belongs fails loudly, and so does every path an origin publishes,
mounts, or looks up, in Rust and JS, so no broadcast exists that no prefix can name and that
pre-0.22 subscribers would read as a wildcard. Step 2 decides whether both refusals outlive
the alias: lifting them together makes `*` an ordinary path byte.

## Required

- [Cut 0.23](/quest/0.24/cycle-cut.md) - 0.22 still writes subtree patterns and `peer`
