# [M] Narrow public crate roots in moq-relay, moq-tokio, and moq-auth

## Goal

Replace all remaining root glob re-exports (`pub use *;`) in `moq-relay` and `moq-auth` with explicit curated export lists (matching `moq-tokio/src/lib.rs`), tighten internal submodules and helper visibility across `moq-relay` and `moq-tokio` so internal refactors stop breaking downstream crates, and derive `PartialEq` on pure config structs (such as `moq_relay::stats::Config` once non-serializable hooks move off it).

Non-goals: narrowing `moq-net` / `moq-wire*` crate roots (split into [narrow-moq-net-crate-root](/quest/0.23/narrow-moq-net-crate-root.md) so `moq-relay`, `moq-tokio`, and `moq-auth` do not wait on `cutover-rs.md`), gating `usage-rs` behind a `cli` feature (the maintainer decided on 2026-12-25 to keep `usage-rs` unconditional), or changing wire protocols.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Narrow `moq-relay`, `moq-tokio`, `moq-net`, and `moq-auth` crate roots in `0.23` (explicit curated root exports instead of `pub use *`, narrower internal module visibility, and `PartialEq` on config structs where applicable) while keeping `usage-rs` unconditional (rejected: gating `usage-rs` behind a `cli` feature).

Split 2026-12-28 (`/quest-plan` parallelism audit): move `rs/moq-net/src/lib.rs` (the only crate waiting on [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md)) into [narrow-moq-net-crate-root.md](/quest/0.23/narrow-moq-net-crate-root.md) so `moq-relay`, `moq-tokio`, and `moq-auth` run immediately in parallel.

Verified state on `main`:
- `rs/moq-tokio/src/lib.rs:96-108` already enumerates its root re-exports explicitly (`// Enumerated rather than globbed, so the root surface is a deliberate list`), whereas:
  - `rs/moq-relay/src/lib.rs` uses 4 `pub use *;` globs (`config::*`, `connection::*`, `relay::*`, `test_support::*`) plus the duplicate `pub use session::activity;`.
  - `rs/moq-auth/src/lib.rs` uses 11 `pub use *;` globs (`access::*`, `algorithm::*`, `claims::*`, `error::*`, `grant::*`, `key::*`, `key_id::*`, `rate::*`, `request::*`, `set::*`, `token_id::*`).
- Internal-leaning `pub mod`s with verified workspace callers:
  - `rs/moq-relay/src/lib.rs`: `pub mod internal` (`Config`, `Internal`, used by `moq-cli` tests), `pub mod listener` (`Server`, used by `moq-cli/src/{auth.rs,web.rs}` and referenced in `moq-auth/src/serve.rs` docs), `pub mod runtime` (`Config`, `Workers`, referenced by `moq_relay::Config::runtime` and tests), `pub mod handoff`, `pub mod limits`, `pub mod session`, `pub mod shutdown` (`Observer`, `Signals`, `Trigger`, used by `moq-cli`).
  - `rs/moq-tokio/src/lib.rs`: `pub mod accept`, `pub mod failover` (`Attempt`, `Failure`, referenced by `Error`), `pub mod panic` (`isolate`, `count`, `message`, used by `moq-ffi`, `libmoq`, `moq-cli`), `pub mod secret` (`Secret`, `Error`, `Redacted`), `pub mod worker`.
- `rs/moq-relay/src/stats.rs:41`: `moq_relay::stats::Config` lacks `PartialEq` (partly because programmatic hooks `registry` and `observer` currently sit on it).

Implementation guidance:
- **Replace root `pub use *;` globs with explicit export lists**:
  - Audit every item currently re-exported by `pub use *;` in `rs/moq-relay/src/lib.rs` and `rs/moq-auth/src/lib.rs`.
  - Replace each glob with an explicit curated `pub use ...::{...};` list (matching `rs/moq-tokio/src/lib.rs`), keeping intentional public entry points at the root and leaving module-internal helpers either `pub(crate)` or scoped inside their owning module.
- **Narrow `pub mod` visibility and leak-prone helpers in `moq-relay` and `moq-tokio`**:
  - Drop the duplicate `moq_relay::activity` re-export path (keep one canonical `moq_relay::session::activity` path, decided 2026-12-28).
  - Audit each `pub mod` in `rs/moq-relay/src/lib.rs` and `rs/moq-tokio/src/lib.rs`:
    - Demote crate-only items and modules to `pub(crate)` where no external/embedder contract requires them (for example, `moq_tokio::secret::Redacted`, internal fields/constructors, and non-embedder plumbing inside `moq_relay::{internal,listener,runtime}`, keeping config types referenced by `moq_relay::Config` reachable and any shared workspace helper like `moq_tokio::panic::isolate` / `moq_relay::listener::Server` cleanly scoped or consolidated so `moq-cli` and `moq-ffi` stay clean).
    - Where a module exists only for `moq-cli` or `moq-ffi` within the workspace and has no external stability contract, decide per item whether it belongs as a clean documented public API, a narrowed re-export, or moved to the single crate that uses it.
- **Derive `PartialEq` (and `Eq` where valid) on pure data config structs**:
  - Audit the remaining `Config` structs (`moq-auth`, plus any in `moq-tokio` outside `moq_relay::Config`, whose own tree already derives it), deriving `PartialEq` (and `Eq` where fields allow) so embedders and config-reload checks can compare configs directly without hand-writing field-by-field comparisons.
- **Migration & verification**:
  - Document any removed or relocated root re-exports and narrowed modules in PR `## Impact` for `MIGRATE.md` assembly at the `0.23` cut (`sh/migrate.sh` forbids editing published `MIGRATE.md` files before the cut), and mark the PR with `!`.
  - Run `just check` and verify `cargo doc --no-deps` renders clean, intentional crate roots with zero `missing_docs` warnings.
- **Downstream follow-ups**:
  - Update imports in `moq-dev/moq.pro`, `kixel-ai/kixel.ai`, `moq-dev/obs`, and `moq-dev/studio` when upgrading to `0.23`.

Public API: breaking across `moq-relay`, `moq-tokio`, and `moq-auth` (narrowed crate roots and submodule visibility, removal of duplicate `moq_relay::activity` path; additive `PartialEq` derives on config structs; lands in `phase = "breaking"`). Wire: none.

## Related

- [Narrow public crate roots in moq-net and moq-wire](/quest/0.23/narrow-moq-net-crate-root.md) - sibling `moq-net` / `moq-wire*` crate-root narrowing after `cutover-rs.md`
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - settles `moq-net` / `moq-wire*` root exports separately
