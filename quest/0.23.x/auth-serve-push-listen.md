# [S] Add moq auth serve push/listen flags and --mtls-link guard

## Goal

Expose cohesive `moq auth serve` push/listen authorization flags (`--public-push`, `--public-listen`, `--mtls-push`, `--mtls-listen`, plus `[public]`/`[mtls]` `push`/`listen` TOML settings) in `0.23.x` once `kixel-00-wip` is default in `0.23.0`, enforcing per-certificate rules for push/listen-only `--mtls-link` grants (preserving fail-closed `revoked = true` precedence) and documenting the `Role::Mesh` trust boundary clearly.

Non-goals: changing `moq-relay`'s Kixel embedder API (owned by [relay-kixel-embedder-api](/quest/0.23/relay-kixel-embedder-api.md) in `0.23.0`) or letting server-wide `--mtls-push`/`--mtls-listen` satisfy `--mtls-link`.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14431` from `0.22`, fold `auth-serve-mtls-link-push-guard.md` (`#14435`), and require per-certificate rules for push/listen-only `--mtls-link` grants rather than letting server-wide `--mtls-push`/`--mtls-listen` satisfy `--mtls-link` (rejected: allowing server-wide `--mtls-push`/`--mtls-listen` to satisfy `--mtls-link`, which would turn every CA-verified cert into a trusted `Role::Mesh` peer able to assert publisher `Metadata`).

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ split this additive `moq auth serve` CLI/TOML half into `0.23.x` while keeping `moq-relay`'s `Cluster::kixel()` rename/embedder API in `0.23.0` ([relay-kixel-embedder-api](/quest/0.23/relay-kixel-embedder-api.md)) ahead of `_kixel` promotion.

Design constraints learned from `#14431` and `#14435`:

- Preserve fail-closed `revoked = true` precedence over all server-wide `[mtls]` roles; enforce the settled `--mtls-link` trust boundary at both config and authorization time so unrelated certificate rules can never bypass it:
  - In `moq-cli` (`rs/moq-cli/src/auth.rs`): reject `--mtls-link` whenever server-wide `--mtls-push`/`--mtls-listen` is configured while both `--mtls-publish` and `--mtls-subscribe` are empty (regardless of whether `mtls.certificates` contains rules such as a `revoked = true` entry), in addition to rejecting bare `--mtls-link`.
  - In `moq-auth` (`rs/moq-auth/src/serve.rs`): never inherit server-wide `self.mtls_link` onto a push/listen-only grant (a certificate whose resulting grant has empty `publish` and `subscribe` receives `link` only from its own per-certificate `rule.link`, never from `self.mtls_link`).
  - Test end-to-end: rejecting bare `--mtls-link`; rejecting `--mtls-link` with server-wide `--mtls-push`/`--mtls-listen` even when an unrelated certificate rule (such as `revoked = true`) is present; verifying another CA-verified certificate cannot inherit `Link::Peer` on a push/listen-only grant; admitting per-certificate push/listen-only Kixel links only on relays with Kixel enabled while refusing ordinary MoQ sessions; and revoking via `revoked = true` or leaf rule.

Validation:

- Run `just rs fast moq-auth`, `just rs fast moq-cli`, `bun run --cwd doc check`, and `quest gate just ci`.

Public API: additive `moq auth serve` CLI/TOML flags (`--public-push`, `--public-listen`, `--mtls-push`, `--mtls-listen`). Wire: none.

## Required

- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - promotes `kixel-00-wip` to default before exposing push/listen serve flags

## Closes

- [#14435](https://github.com/moq-dev/moq/issues/14435)

## Related

- [Design moq-relay Kixel embedder API](/quest/0.23/relay-kixel-embedder-api.md) - `0.23.0` `Cluster::kixel()` embedder API
