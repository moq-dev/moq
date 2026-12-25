# [S] Add version capability filtering to moq-net and @moq/net

## Goal

Add an additive capability-based version filter to `moq_net::Version` / `Versions` (`rs/moq-net/src/version.rs`) and `@moq/net` (`js/net/src/connection/connect.ts` and exported version helpers), so callers that require a wire capability (such as in-band auth, named stream identities, or hidden broadcasts) filter supported versions by capability instead of hardcoding draft strings like `"moq-lite-07"` or `"moq-lite-07-wip"`.

Non-goals: exposing `Version`'s internal `Draft` enum, adding public API for IETF-only features (forbidden by `AGENTS.md`), or changing the default offered version list.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Add an additive capability filter on `moq_net::Version` / `Versions` and `@moq/net` in `0.22.x` so downstream apps and relays stop hardcoding `"moq-lite-07"` strings (rejected: leaving callers to pin explicit draft names).

Verified state on `main` (`7ae570519b`):
- `rs/moq-net/src/version.rs:63-105, 226-270`: `Version` already has `has_request_path(&self) -> bool` (public) and `has_setup_token(self) -> bool` (`pub(crate)`), while `Versions` has `Default` (every default-offered version), `filter(&Versions)`, `select(Version)`, and `iter()`. Nothing lets a caller ask for versions supporting in-band auth, named identities, or hidden broadcasts without parsing `"moq-lite-07"`.
- `js/net/src/connection/connect.ts:147-193`: `DEFAULT_VERSIONS` already includes `"moq-lite-07"` by default, and internal `hasSetupToken` checks `Lite.hasAuth`, but `@moq/net` does not expose a public capability filter or version helper (callers pass raw `versions?: readonly string[]`, so `moq-dev/studio` hardcodes `"moq-lite-07-wip"`, which already drifted when `moq-lite-07` dropped `-wip`, and `moq-dev/moq.pro` / `kixel-ai/kixel.ai` hardcode `"moq-lite-07"`).

Implementation guidance:
- **Rust (`rs/moq-net/src/version.rs`)**:
  - Define an additive capability descriptor or predicate methods on `Version` and a filter on `Versions` (respecting `AGENTS.md`: hide draft names behind `moq-net`'s API, no special-case sentinels, no IETF-only features). For example:
    - Predicate methods on `Version` matching `has_request_path(&self) -> bool`:
      - `pub fn has_auth(&self) -> bool` (in-band `AUTH` stream / SETUP token support)
      - `pub fn has_identity(&self) -> bool` (named broadcast/stream identities carried on the wire)
      - `pub fn has_hidden(&self) -> bool` (hidden `.`-prefixed broadcast discovery rules / explicit hidden handling)
      - (Audit `rs/moq-net/src/lite/version.rs` to verify exact capability boundaries for each draft so every predicate reads from one source of truth.)
    - Filter method on `Versions` (e.g. `pub fn retain(&self, f: impl Fn(&Version) -> bool) -> Option<Versions>` or `Versions::supporting(Capabilities)` returning `Option<Versions>` / `Versions` where empty is handled via `Option`, matching `Versions::filter`'s `Option<Versions>` return type).
- **JS (`js/net/src/connection/connect.ts`, `js/net/src/index.ts`, `js/net/api/index.api.md`)**:
  - Mirror the capability filter in `@moq/net` under a clean namespace or export (for example `Version.supporting({ auth?: true, identity?: true, hidden?: true, requestPath?: true }): string[]` or `Versions.filter(...)`), backed by the same `VERSIONS` table used by `offer()` and `checkVersions()`, so `new Connection({ url, versions: Version.supporting({ auth: true }) })` works without spelling any draft string.
  - Keep `DEFAULT_VERSIONS` ordering (most-preferred first) and leave opt-in drafts (`moq-transport-23`) excluded unless explicitly included.
  - Regenerate `js/net/api/index.api.md` via `just js fix`, and run `just api-diff --deny`.
- **Internal cleanup & tests**:
  - Replace internal hardcoded `"moq-lite-07"` capability checks inside `rs/` (where the test/caller is asking for a capability rather than testing a specific draft's wire encoding, e.g. `rs/moq-hls/src/server/mod.rs:1214`) if clean.
  - Add unit tests in `rs/moq-net/src/version.rs` and `js/net/src/connection/connect.test.ts` verifying every draft's capability flags and ensuring Rust and JS agree on every shared version.
  - Document in `doc/lib/rs/moq-net.md` and `doc/lib/js/net.md`.
- **Downstream follow-ups**:
  - Once released, `moq-dev/moq.pro`, `kixel-ai/kixel.ai`, and `moq-dev/studio` (`js/join/src/renew.ts`) can replace hardcoded `"moq-lite-07"` / `"moq-lite-07-wip"` strings with capability filters.

Public API: additive (capability predicates on `moq_net::Version` and filtering on `moq_net::Versions`, mirrored in `@moq/net`). Wire: none.

## Related

- [Single-source moq-ffi Nix/CMake pinning, js/workspaces.json, and -wip ALPN policy](/quest/0.22.x/single-source-pinning-and-wip-alpn.md) - prevents `-wip` ALPN string churn from breaking downstream callers
- [Consolidate URL redaction/JWT helpers and add @moq/auth renew()](/quest/0.22.x/credential-url-redact-and-renew.md) - sibling helper for auth-capable sessions
