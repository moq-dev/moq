# [L] Spike: Collapse origin scope/mount methods into origin::View, move listing options off origin::Consumer, and name RouteMeta

## Goal

Implement as a spike in `0.23` and evaluate after implementation whether three coordinated cleanups in `rs/moq-net/src/model/origin.rs` shrink `origin`'s API surface and eliminate subtle chaining-order bugs:

1. **Declarative `origin::View`**: replace the six chaining methods duplicated across `origin::Producer` and `origin::Consumer` (`scope`, `scope_exact`, `exclude`, `exclude_hidden`, `mount`, `mount_exact`) with a declarative `origin::View` builder applied atomically via `producer.view(view)` / `consumer.view(view)` (while keeping a one-line `scope(root, scope)` shorthand and accepting both static `Prefixes` and dynamic `&origin::Scope` from [origin-scope/model](/quest/0.23/origin-scope/model.md)), so mount/exclude/exact-scope ordering traps vanish and validation runs once in a single call.
2. **Listing options off `origin::Consumer`**: move the listing-only `covering()` toggle off `origin::Consumer` onto an explicit options struct passed to `routes(opts)` / `announced(opts)`. Keep both `local()` and `with_hidden(bool)` on `origin::Consumer` because both affect session serving as well as listing (`rs/moq-net/src/ietf/publisher.rs:6958,7158` reads `origin.includes_hidden()` on the publisher handle).
3. **Named `RouteMeta` struct**: replace the internal 10-tuple `RouteMeta` alias (`rs/moq-net/src/model/origin.rs:1221-1232`, indexed by `.0`..`.9`) with a named struct.

Because this is an **API-shape spike**, build the full change in a draft PR, inspect the real before/after diff across `moq-net`, `moq-relay`, `moq-cli`, `moq-ffi`, and tests, and pause for a maintainer keep/revise/drop verdict before merging (never auto-merge).

Non-goals: changing `origin::Scope`'s dynamic cascading-revocation semantics ([origin-scope/model](/quest/0.23/origin-scope/model.md)) or changing `Route` drop semantics ([origin-route-drop-closes-broadcast-spike](/quest/0.23/origin-route-drop-closes-broadcast-spike.md)).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit):

- ✅ Spike in `0.23`: replace the six scope/mount methods (`scope`, `scope_exact`, `exclude`, `exclude_hidden`, `mount`, `mount_exact`) on `Producer` and `Consumer` with `origin::View` + `view(View)`, keep a one-line `scope(root, scope)` shorthand, move listing-only `covering` off `origin::Consumer` onto `routes(opts)` / `announced(opts)` (keeping both `local()` and `with_hidden(bool)` on `Consumer`, since `ietf/publisher.rs:6958,7158` reads `includes_hidden()` for session serving), replace the 10-tuple `RouteMeta` with a named struct, and cross-link [origin-scope/model](/quest/0.23/origin-scope/model.md) so dynamic `origin::Scope` plugs into both `origin::View` and `scope(root, scope)` (rejected: keeping all six chaining methods; dropping the `scope()` shorthand; removing `Consumer::with_hidden`).
- ✅ Treat this API shape as a spike and evaluate after implementation whether `origin::View` + listing options are a clear ergonomic improvement over the existing chaining methods before merging or dropping.

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/rust2-wasm/`, keep `js/net` hand-written until a measured `rattle2` replacement exists, and restore `js/net` cross-package parity here (rejected: replacing all JS protocol packages with `snek js` now; deferring changes until `rattle2`'s WasmGC spike reports). Mirror any kept `origin::View` / `ListOptions` API shape in `js/net/src/origin.ts` and `js/net/api/index.api.md` per `AGENTS.md` Cross-Package Sync (`RouteMeta` is internal Rust).

Steps:

1. **Declarative `origin::View` (`rs/moq-net/src/model/origin.rs`)**:
   - Define `origin::View` (e.g., `View::new().root(...).prefixes(prefixes_or_dynamic_scope).exact(...).exclude(...).exclude_hidden(...).mount(...).mount_exact(...)`) and apply it in one atomic validation pass via `Producer::view(&self, view: View) -> Result<Producer, Error>` and `Consumer::view(&self, view: View) -> Result<Consumer, Error>`, preserving strict monotonic narrowing against the parent handle's existing scope/exclusions/mounts.
   - Keep `Producer::scope(root, scope)` and `Consumer::scope(root, scope)` as a concise shorthand delegating to `view(...)`, coordinating with [origin-scope/model](/quest/0.23/origin-scope/model.md) if dynamic `origin::Scope` has already landed (or leaving a clean conversion slot for it).
   - Remove `scope_exact`, `exclude`, `exclude_hidden`, `mount`, and `mount_exact` from `Producer` and `Consumer`.
2. **Listing options (`rs/moq-net/src/model/origin.rs`)**:
   - Introduce `origin::ListOptions` (starting with `covering: bool`, defaulting to `false`, plus optional `hidden: Option<bool>` override only if needed while keeping `Consumer::with_hidden` as the handle/session default) passed to `routes` / `announced` (compare `routes_with` / `announced_with` vs `impl Into<Option<ListOptions>>` ergonomics in the spike).
   - Remove `Consumer::covering`; keep `Consumer::local()` and `Consumer::with_hidden(bool)` on `Consumer` (both control session serving in `rs/moq-net/src/ietf/publisher.rs`).
3. **Named `RouteMeta` (`rs/moq-net/src/model/origin.rs`)**:
   - Replace the 10-tuple `type RouteMeta = (...)` and 2-tuple `type Standing = (...)` with named private structs, replacing all `.0`..`.9` tuple indexing with self-documenting field names.
4. **Migrate workspace callers (`moq-relay`, `moq-cli`, `moq-ffi`, `moq-net` tests/benches, and `js/net/src/origin.ts` + `js/net/api/index.api.md` + JS callers) and verify** with `just check` (plus `just test interop --all` if `moq-ffi` changes).
5. **Post-implementation evaluation (required before merging)**:
   - Report in the draft PR: net LOC delta, concrete before/after diffs of multi-step scoping/mounting sites (especially `moq-relay`'s `Cluster::scope_session`, `origin/tests.rs`, and `js/net`), whether `origin::View` genuinely improves readability or adds builder ceremony for single-modifier calls (`exclude` / `mount`), and a per-piece recommendation (View vs listing options vs RouteMeta).
   - Add a `Maintainer:` decision under PR `## Waiting` (keep all / keep a subset / revise / drop and close). Do not merge until the maintainer signs off on the implemented shape.

Public API: breaking in `moq-net` and `@moq/net` (`origin::View` replaces `scope_exact`/`exclude`/`exclude_hidden`/`mount`/`mount_exact`, `Consumer::covering` moves onto listing options while `local` and `with_hidden` stay on `Consumer`; spike in `0.23`, evaluated by maintainer before merging or closing). Wire: none.

## Related

- [Dynamic revocable origin::Scope in moq-net model](/quest/0.23/origin-scope/model.md) - dynamic `origin::Scope` plugs into `origin::View` and `scope(root, scope)`
- [Unify Session and moq-relay live auth onto dynamic origin::Scope](/quest/0.23/origin-scope/session.md) - updates `Cluster::scope_session` call sites
- [Spike: Make dropping the last Rust origin::Route close its owned broadcast](/quest/0.23/origin-route-drop-closes-broadcast-spike.md) - sibling `origin` API spike
- [moq-dev/moq#11250](https://github.com/moq-dev/moq/issues/11250) - exact-path scoping (`scope_exact` / `mount_exact`) semantics that `origin::View` preserves
