# [M] Add local exact-path mount_exact and scope_exact on moq-net Origin

## Goal

Add `Producer::mount_exact(at, target)` and `Producer::scope_exact(root, paths)` / `Consumer::scope_exact(root, paths)` on Rust `moq_net::origin`, plus the matching `Producer.scopeExact(root, paths)` counterpart in JS `@moq/net` (mirroring existing `Producer.scope()`), so callers can mount or scope exact broadcast paths without also exposing broadcasts published beneath them, enforced via local filtering while keeping `Origin`'s prefix-based grants and wire interests unchanged. Non-goals: wire changes (any `moq-lite-08-wip` exact-subscribe wire feature is out of scope), reintroducing wildcard or exact patterns into `Prefixes`, or adding `mount`, `exclude`, or `Consumer.scope` to `js/net`.

## Plan

Decided 2026-12-10 (maintainer, `/quest-import` of [moq-dev/moq#11250](https://github.com/moq-dev/moq/issues/11250)):

- ✅ Plan in `0.22.x` as local-only filtering on `Origin`, with no wire change (rejected: deferring to a `moq-lite-08-wip` wire `exact: true` flag, which would need special prefix-route handling on the wire; closing as won't-fix).
- ✅ Expose positive exact-path methods (`Producer::mount_exact(at, target)`, `Producer::scope_exact(root, paths)`, and `Consumer::scope_exact(root, paths)` in Rust, plus JS `Producer.scopeExact(root, paths)` for `AGENTS.md` cross-package sync with `Producer.scope()`) rather than a negative exclusion modifier (rejected: `exclude_children` / `exclude_beneath` / `exclude_subpaths`, `exclude(prefix).exact()`, `scope_exact`-only, or `mount_exact`-only).

Guidance:

1. **Exact mounts (`Producer::mount_exact(at, target)` in `rs/moq-net/src/model/origin.rs`)**:
   - Mirrors `Producer::mount(at, target)`'s validation, authorization, non-chaining overlap rules, and read-only semantics at `at`, except the mount matches and translates only exact `at` <-> `target` (never `at/rest` <-> `target/rest`).
   - A broadcast published at `target/x` is neither announced nor requestable under `at/x`, while a covering prefix claim at or above `target` still serves exact requests for `at` (resolving to `target`).
   - Check overlap rules carefully: mounting `at` exact still forbids publishing at `at`, and `OriginScope` / `Mount` translate interests and route listings cleanly without leaking descendants of `target`.
2. **Exact scopes in Rust (`Producer::scope_exact(root, paths)` and `Consumer::scope_exact(root, paths)` in `rs/moq-net/src/model/origin.rs`)**:
   - Accepts a `root` (relative to the handle's root, matching `scope`) and an exact set of relative `Path`s (for example `impl IntoIterator<Item = Path>` or `&[Path]`, matching `origin.rs` conventions).
   - Narrows `OriginScope` locally so only those exact paths (intersected with the parent handle's existing scope, mounts, and exclusions) are publishable, discoverable via `announced()`/`routes()`, and requestable via `request()`/`follow()`. Wire interests and `allowed()` remain prefix-based (`Prefixes`) and local filtering drops descendants (`path != exact && path.has_prefix(exact)`).
   - Update session discovery and whole-tree routing predicates (`Consumer::reaches` and `Consumer::covers` in `rs/moq-net/src/model/origin.rs`) to honor exact scopes so a lite-07 peer scoped to exact `room` cannot discover or route `room/private` while wire grants remain prefix-based.
   - Composing `scope_exact` with subsequent `scope()`, `scope_exact()`, `exclude()`, `mount()`, and `mount_exact()` must always narrow monotonically and never widen access (return `StreamError::Unauthorized` on empty intersection, `BoundsExceeded` on path limit overflow, and reject `*` in `root` or exact paths).
3. **Exact scopes in JS (`Producer.scopeExact(root, paths)` in `js/net/src/origin.ts`)**:
   - Mirror `Producer.scope(root, prefixes)` with `Producer.scopeExact(root, paths)` (keeping `js/net` limited to exact scoping, since `js/net` has no `mount`, `exclude`, or `Consumer.scope`).
   - Enforce the same local exact-path filtering across publishing, reads via `.consume()`, route discovery, and `covers` / session authorization while keeping wire interests prefix-based, and compose monotonically with `scope()` and `scopeExact()`.
4. **Verify**: Add thorough unit tests in `rs/moq-net/src/model/origin/tests.rs` (including lite-07 session discovery / `reaches` / `covers` tests ensuring exact `room` never exposes `room/private`), and `js/net/src/origin.test.ts` covering `scopeExact` for publishing, reads, discovery, and narrowing composition. Run `just check` and `just api-diff --deny rust` / `just api-diff --deny js`.

Public API: additive `Producer::mount_exact`, `Producer::scope_exact`, and `Consumer::scope_exact` in `moq-net`, plus additive `Producer.scopeExact` in `@moq/net`. Wire: none.

## Closes

- [#11250](https://github.com/moq-dev/moq/issues/11250)
