# [M] Add local exact-path mount_exact and scope_exact on moq-net Origin

## Goal

Add `Producer::mount_exact(at, target)` and `Producer::scope_exact(root, paths)` / `Consumer::scope_exact(root, paths)` on `moq_net::origin` so callers can mount or scope exact broadcast paths without also exposing broadcasts published beneath them, enforced via local filtering while keeping `Origin`'s prefix-based grants and wire interests unchanged. Non-goals: wire changes (any `moq-lite-08-wip` exact-subscribe wire feature is out of scope), reintroducing wildcard or exact patterns into `Prefixes`, or adding `mount`/`exclude` to `js/net` (which currently exposes only `scope`).

## Plan

Decided 2026-12-10 (maintainer, `/quest-import` of [moq-dev/moq#11250](https://github.com/moq-dev/moq/issues/11250)):

- ✅ Plan in `0.22.x` as local-only filtering on `moq_net::origin`, with no wire change (rejected: deferring to a `moq-lite-08-wip` wire `exact: true` flag, which would need special prefix-route handling on the wire; closing as won't-fix).
- ✅ Expose positive exact-path methods (`Producer::mount_exact(at, target)` plus `Producer::scope_exact(root, paths)` and `Consumer::scope_exact(root, paths)`) rather than a negative exclusion modifier (rejected: `exclude_children` / `exclude_beneath` / `exclude_subpaths`, `exclude(prefix).exact()`, `scope_exact`-only, or `mount_exact`-only).

Guidance:

1. **Exact mounts (`Producer::mount_exact(at, target)` in `rs/moq-net/src/model/origin.rs`)**:
   - Mirrors `Producer::mount(at, target)`'s validation, authorization, non-chaining overlap rules, and read-only semantics at `at`, except the mount matches and translates only exact `at` <-> `target` (never `at/rest` <-> `target/rest`).
   - A broadcast published at `target/x` is neither announced nor requestable under `at/x`, while a covering prefix claim at or above `target` still serves exact requests for `at` (resolving to `target`).
   - Check overlap rules carefully: mounting `at` exact still forbids publishing at `at`, and `OriginScope` / `Mount` translate interests and route listings cleanly without leaking descendants of `target`.
2. **Exact scopes (`Producer::scope_exact(root, paths)` and `Consumer::scope_exact(root, paths)`)**:
   - Accepts a `root` (relative to the handle's root, matching `scope`) and an exact set of relative `Path`s (for example `impl IntoIterator<Item = Path>` or `&[Path]`, matching `origin.rs` conventions).
   - Narrows `OriginScope` locally so only those exact paths (intersected with the parent handle's existing scope, mounts, and exclusions) are publishable, discoverable via `announced()`/`routes()`, and requestable via `request()`/`follow()`. Wire interests and `allowed()` remain prefix-based (`Prefixes`) and local filtering drops descendants (`path != exact && path.has_prefix(exact)`).
   - Composing `scope_exact` with subsequent `scope()`, `scope_exact()`, `exclude()`, `mount()`, and `mount_exact()` must always narrow monotonically and never widen access (return `StreamError::Unauthorized` on empty intersection, `BoundsExceeded` on path limit overflow, and reject `*` in `root` or exact paths).
3. **Verify**: Add thorough unit tests in `rs/moq-net/src/model/origin/tests.rs` covering `mount_exact` (broadcast at `local` exposed as `remote`, broadcast at `local/x` hidden and unrequestable as `remote/x`, covering claim on `local` still serving exact `remote`, mixing `mount_exact` with regular subtree `mount`), `scope_exact` on both `Producer` and `Consumer` (standalone and chained after `mount`), and composition with `scope`/`exclude`/`exclude_hidden`. Run `just check` and `just api-diff --deny rust`.

Public API: additive `Producer::mount_exact`, `Producer::scope_exact`, and `Consumer::scope_exact` in `moq-net`. Wire: none.

## Closes

- [#11250](https://github.com/moq-dev/moq/issues/11250)
