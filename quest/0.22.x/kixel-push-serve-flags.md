# [S] Expose push and listen flags and settings in moq auth serve

## Goal

`moq auth serve` accepts `--public-push`, `--public-listen`, `--mtls-push`, and `--mtls-listen` (and their `[public]` and `[mtls]` TOML settings), keeps the `--mtls-link` guard requiring `publish`, `subscribe`, or a certificate rule until relays carry pushes, warns operators in flag help text that `0.22` relays up to `0.22.6` refuse grants carrying `push`/`listen` (earlier relays ignore them), and updates the certificate revocation recipe in `doc/bin/relay/auth.md` so omitted `push`/`listen` roles cannot silently inherit server-wide `[mtls]` grants (noting that `push`/`listen` keys require a `moq` (`moq-cli`) newer than `0.22.9`, or the first `moq-cli` release containing them).

## Plan

Verified state on `main`:
- `rs/moq-auth/src/serve.rs`: `Policy::decide_root` already honours `self.public` (`push`/`listen`) and `self.mtls` (`push`/`listen`), copying them onto `Grant`, and `[mtls.certificates.*]` rules inherit server-wide `mtls.push` / `mtls.listen` when omitted (`rule.push.unwrap_or_else(|| self.mtls.push.clone())`).
- `rs/moq-cli/src/auth.rs`:
  - `PublicRules` and `MtlsRules` currently parse only `publish` and `subscribe`.
  - `PublicSettings` and `MtlsSettings` (`usage_rs::Config` registry structs used by `moq_tokio::cli::Merge` and checked by `the_settings_registry_matches_the_flags`) currently register only `publish` and `subscribe`.
  - `Serve::policy()` checks `mtls.link.is_some() && mtls.publish.is_empty() && mtls.subscribe.is_empty() && mtls.certificates.is_empty()` and constructs `Permissions::new(publish, subscribe)` without `.with_push(...)` or `.with_listen(...)`.
- `doc/bin/relay/auth.md`: both `[mtls.certificates.3f2a...]` (affiliate scoping) and `[mtls.certificates.9c41...]` (leaf revocation) currently set only `publish` and `subscribe`, omitting `push` and `listen`.

Steps:

1. **CLI flags & TOML settings (`rs/moq-cli/src/auth.rs`)**:
   - Add repeatable `push: Vec<Prefix>` (`--public-push`, `public.push`) and `listen: Vec<Prefix>` (`--public-listen`, `public.listen`) to `PublicRules`, and `push: Vec<Prefix>` (`--mtls-push`, `mtls.push`) and `listen: Vec<Prefix>` (`--mtls-listen`, `mtls.listen`) to `MtlsRules`.
   - Include a rollout warning in the flag docstrings (especially `--public-push` and `--public-listen`, and matching `--mtls-push`/`--mtls-listen`) that `0.22` relays up to `0.22.6` refuse any grant containing `push` or `listen`, while relays before `0.22` ignore those fields.
   - Add `push: Option<Vec<String>>` and `listen: Option<Vec<String>>` to `PublicSettings` and `MtlsSettings` bound to the four new flags so `[public]` and `[mtls]` TOML keys merge cleanly with CLI overrides.
   - Update `Serve::policy()` to wire `push` and `listen` into both `policy.public` and `policy.mtls` via `.with_push(...).with_listen(...)`, keeping the `--mtls-link` guard requiring `publish`, `subscribe`, or a per-certificate rule until relays admit push/listen-only sessions (currently refused by `rs/moq-relay/src/auth/refresh.rs`).
2. **Documentation (`doc/bin/relay/auth.md`)**:
   - In the same PR, add `push = []` and `listen = []` to both `[mtls.certificates.3f2a...]` (affiliate scoping) and `[mtls.certificates.9c41...]` ("Revoke a single leaf certificate") recipes, state beside those recipes that `push` and `listen` require a `moq` (`moq-cli`) newer than `0.22.9` (or the first `moq-cli` release containing them; `Rule` uses `deny_unknown_fields`, so older `moq auth serve` releases must omit them or policy reload will reject the file), and state the role-inheritance rule once in `## mTLS` prose so operators know an omitted role inherits the server-wide `[mtls]` grant.
   - Mention the new `--public-push` / `--public-listen` / `--mtls-push` / `--mtls-listen` options where `moq auth serve` rules are documented.
3. **Tests & checks**:
   - Extend `rs/moq-cli/src/auth.rs` tests to cover CLI parsing, TOML merging, CLI-over-TOML override, `--mtls-link` rejecting push/listen-only configs until relays carry pushes, and end-to-end `Policy::decide` behavior (including per-certificate inheritance and explicit `push = []`/`listen = []` revocation).
   - Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: additive CLI flags (`--public-push`, `--public-listen`, `--mtls-push`, `--mtls-listen`) and TOML keys (`public.push`, `public.listen`, `mtls.push`, `mtls.listen`) on `moq auth serve`. Wire: none (`0.22` relays up to `0.22.6` refuse grants carrying `push`/`listen`; earlier relays ignore them).

## Closes

- [#14090](https://github.com/moq-dev/moq/issues/14090)

## Related

- [Add N:1 anycast Service::MoqPush (LISTEN/PUBLISH) to kixel-00-wip, moq-net, and opt-in moq-relay](/quest/0.22.x/kixel-moq-push.md) - anonymous and mTLS push/listen consumers once relays carry pushes
