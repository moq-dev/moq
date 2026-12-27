# [S] Grants stop spelling prefixes as subtree patterns

## Goal

Tokens, key scopes, and auth server grants carry bare prefixes, and `moq-auth` and
`@moq/auth` hold no `foo/**` alias. [moq-dev/moq#9251](https://github.com/moq-dev/moq/pull/9251)
made grants prefixes and added the alias both ways, so 0.22 works beside releases that read
a grant member as a pattern. It comes out in two steps, one per version migration, so no
pair of releases a deployment runs side by side ever narrows or refuses a grant.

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

The alias is `alias` in `rs/moq-auth/src/wire.rs`. In JS it is `readPrefix`, `readPrefixes`,
`WirePrefixListSchema`, `WireAccessSchema`, `WirePublishSchema`, `writtenAccess`, `writtenPublish`,
and `writtenScope` in `js/auth/src/wire.ts`, with their uses: `WrittenAccessSchema` and
`PublishSchema`'s transform in `js/auth/src/contract.ts`,
`ScopeSchema`'s last transform and `Scope.allows` in `js/auth/src/claims.ts`, and `toPublic` in
`js/auth/src/key.ts`. Each is marked `TEMPORARY MIGRATION`.

1. **Write bare prefixes** in the first version migration after 0.22, so it ships in 0.23.0
   and never in a 0.22 patch (see Waiting). Delete Rust's `Written` and JS's `writtenAccess`,
   `writtenPublish`'s respelling, and `writtenScope`, so `GrantSchema`, `ScopeSchema`, and `Key.public` output bare prefixes,
   and a typed `Grant` or key is again the JSON to write. Keep the read: 0.22 issuers and auth
   servers still write `foo/**`, and `Scope.allows` still reads it. Flip the pins
   (`tests/integration/released_token.rs`, `rate.json`, the grant cross-language vector, the corpus) and
   the wire-compat token lane, where a released (then 0.22) verifier reads both spellings.
   The same PR deletes interop.sh's compat `**` probe, since the released relay then reads
   `public = ""`, and rewrites this quest to step 2.
2. **Delete the read** in the version migration after that: `foo/**` and `**` are refused in
   tokens, key scopes, and grants like every other wildcard, with the message naming the
   prefix to write. `moq auth sign` caps no lifetime, so the migration note covers every token
   still valid at the upgrade, not only unbounded ones: re-mint each that carries the alias, and
   each still-needed token signed by a key that was regenerated. Editing a key's scope in place
   keeps its `kid` and secret, so its bare-prefix tokens stay valid. `moq auth generate` writes
   base64url-encoded JSON, so the note says to decode the file first; the decoded JSON can be
   saved as is, since `Key::from_str` reads both. In `moq auth serve`
   (`rs/moq-auth/src/serve.rs:244`), `Format::Key::parse` currently maps key parse errors to
   `Denial::UnknownKey` and `Server::new` does not pre-check key files; validate configured
   `--key` / `--key-dir` / `--key-set` files at startup (or log the parse error with the file path
   and refused `/**` scope rather than returning an opaque `UnknownKey`) and add a test covering
   a key file carrying a legacy `foo/**` scope so the refusal is genuinely loud to operators.
   Delete this quest.

`Prefix` (in `moq-net` and `@moq/net` since
[moq-dev/moq#9800](https://github.com/moq-dev/moq/pull/9800)) refuses any `*` so a pattern
written where a prefix belongs fails loudly, and so does every path an origin publishes,
mounts, or looks up, in Rust and JS, so no broadcast exists that no prefix can name and that
pre-0.22 subscribers would read as a wildcard. Step 2 decides whether both refusals outlive
the alias: lifting them together makes `*` an ordinary path byte.

## Waiting

- Maintainer (action): open the breaking phase of the cycle after 0.22, before step 1 lands. A
  change landed in that cycle's additive phase would ship in a 0.22 patch, which a relay or
  verifier from before 0.22 reads narrower. Check: `version.json` reads `"minor": "0.22"`
  and `"phase"` is `"breaking"`.
