# [L] Spike: Replace moq-ffi session config conflict bags with MoqSessionOrigins, MoqBound, and MoqTlsTrust/Identity

## Goal

Implement as a spike in `0.23` and evaluate after implementation whether replacing the runtime-checked conflict bags in `rs/moq-ffi/src/session.rs` and `rs/moq-ffi/src/server.rs` (`MoqClientConfig`, `MoqServerConfig`, `MoqRequest::accept`, `MoqClientTls`, `MoqQuicConfig`) with typed enums across `moq-ffi` and every retained language wrapper (`py/`, `swift/`, `kt/`, `go/`, `cpp/`, `c/`) makes invalid session configs unrepresentable and eliminates the silent loopback trap on both clients and servers:

1. **Explicit `MoqSessionOrigins` (ending silent loopback on client and server)**: today `crate::origin::resolve_pair` (`rs/moq-ffi/src/origin.rs:297`), shared by `MoqClientConfig`, `MoqServerConfig` (`rs/moq-ffi/src/server.rs:37`), and `MoqRequest::accept` (`server.rs:682`), silently creates one shared loopback origin when both `publish` and `consume` are omitted, whereas setting either creates separate origins. Replace `(publish, consume)` on `MoqClientConfig`, `MoqServerConfig`, and `MoqRequest::accept` with `MoqSessionOrigins::{Separate { publish, consume }, Shared { origin }}` defaulting to `Separate { publish: None, consume: None }` (never silent loopback, and consistent across client and server).
2. **`MoqBound` enum**: replace the paired `(timeout, timeout_unlimited)` and `(idle_timeout, idle_timeout_unlimited)` runtime-exclusive fields (and the `bound(...)` conflict validator at `rs/moq-ffi/src/session.rs:213-223`) with `MoqBound::{Default, Duration(Duration), Unlimited}`.
3. **`MoqTlsTrust` & `MoqTlsIdentity` enums**: replace `MoqClientTls`'s conflicting booleans and optional paths (`insecure`, `roots`, `system_roots`, `fingerprints`, `cert`, `key`) with typed trust and mTLS identity enums mirroring programmatic `tls::Connect` ([tls-connect-enums-spike](/quest/0.23/tls-connect-enums-spike.md)), avoiding empty-trust variants (`Roots` / `Fingerprints` carry at least one entry, or mirror whatever non-empty shape `tls::Connect` uses).

Because this is an **API-shape spike** spanning six language SDKs (and coordinating with [ffi-exporter](/quest/0.23/ffi-exporter.md)), build the change in a draft PR, inspect the generated API ergonomics in Python, Go, Swift, Kotlin, C++, and C, and pause for a maintainer keep/revise/drop verdict before merging (never auto-merge).

Non-goals: duplicating [ffi-drop-niche-client-knobs](/quest/0.23/ffi-drop-niche-client-knobs.md) (`max_unlimited`, `race`, `resolution_delay`, `keylog`) or patching retiring `rs/libmoq`.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit):

- ✅ Spike in `0.23`: replace `(publish, consume)` with `MoqSessionOrigins::{Separate { publish, consume }, Shared { origin }}` (default `Separate`) consistently across `MoqClientConfig`, `MoqServerConfig`, and `MoqRequest::accept` (which share `crate::origin::resolve_pair`), replace `*_unlimited` pairs with `MoqBound`, and replace `MoqClientTls` conflict fields with `MoqTlsTrust` / `MoqTlsIdentity` across `moq-ffi` and all retained bindings (rejected: keeping optional `(publish, consume)` fields with separate default; changing only `MoqClientConfig` and leaving client/server defaults divergent; deferring `moq-ffi` until after `ffi-exporter`).
- ✅ Treat this API shape as a spike and evaluate after implementation (specifically inspecting generated idioms in Python, Go, Swift, Kotlin, C, and C++, where tagged enums can feel great or clunky depending on the binding generator) before merging or dropping.

Steps:

1. **Check [ffi-exporter](/quest/0.23/ffi-exporter.md) status first**: if `rust2`'s exporter has already landed on `main`, build these typed enums into its facade rather than legacy UniFFI records; otherwise prototype on `rs/moq-ffi/src/session.rs` and note exporter compatibility.
2. **Replace conflict bags in `rs/moq-ffi/src/session.rs`, `rs/moq-ffi/src/server.rs`, and `rs/moq-ffi/src/origin.rs`**:
   - Add `MoqSessionOrigins::{Separate { publish: Option<Arc<MoqOriginProducer>>, consume: Option<Arc<MoqOriginProducer>> }, Shared { origin: Arc<MoqOriginProducer> }}` (defaulting to `Separate { publish: None, consume: None }`), apply it across `MoqClientConfig`, `MoqServerConfig`, and `MoqRequest::accept`, and update `crate::origin::resolve_pair` accordingly so client and server share one consistent rule with no silent loopback.
   - Add `MoqBound::{Default, Duration { value: Duration }, Unlimited}` and replace `(timeout, timeout_unlimited)` and `(idle_timeout, idle_timeout_unlimited)`, deleting `fn bound(...)`.
   - Replace `MoqClientTls`'s flat conflict bag with `MoqTlsTrust` (`System`, `Roots { first, rest, system }` or non-empty roots, `Fingerprints { first, rest }` or non-empty pins, `Insecure`) and `MoqTlsIdentity` (`Files { cert, key }`), keeping `host_name: Option<String>`.
3. **Update all retained language wrappers and tests (`py/moq-rs`, `swift/`, `kt/moq`, `go/wrapper`, `cpp/moq`, `c/moq`)** per `AGENTS.md` Cross-Package Sync, keeping ergonomic wrapper defaults/constructors in each language.
4. **Verify**: run `just check` and `just test interop --all`.
5. **Post-implementation evaluation (required before merging)**:
   - Report in the draft PR: concrete before/after client and server construction snippets in Python, Go, Swift, Kotlin, C++, and C, net LOC delta, whether enum variants feel idiomatic in Go/C/C++ wrappers (not just Rust/Swift/Kotlin), whether removing silent loopback on `MoqServerConfig` / `MoqRequest::accept` breaks any real server test/example that expects a shared default origin, and a per-piece recommendation (`MoqSessionOrigins` vs `MoqBound` vs `MoqTlsTrust`/`Identity`).
   - Add a `Maintainer:` decision under PR `## Waiting` (keep all / keep a subset / revise / drop and close). Do not merge until the maintainer signs off on the implemented shape.

Public API: breaking in `moq-ffi` and all retained SDK wrappers (`py/`, `swift/`, `kt/`, `go/`, `cpp/`, `c/`; spike in `0.23`, evaluated by maintainer before merging or closing). Wire: none.

## Related

- [Drop niche client config knobs from moq-ffi and language wrappers](/quest/0.23/ffi-drop-niche-client-knobs.md) - edits the same `MoqClientConfig` / `MoqQuicConfig` structs in `0.23`
- [Switch to rust2's exporter](/quest/0.23/ffi-exporter.md) - replaces UniFFI generator in `0.23`
- [Spike: Separate flat CLI/TOML flags from programmatic moq_crypto::tls::Connect Trust and ClientIdentity enums](/quest/0.23/tls-connect-enums-spike.md) - Rust counterpart for `MoqTlsTrust` / `MoqTlsIdentity`
