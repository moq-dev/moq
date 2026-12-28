# [M] Replace moq-ffi session origin loopback trap and *_unlimited conflict bags with MoqSessionOrigins and MoqBound

## Goal

Eliminate the silent loopback trap and paired `*_unlimited` runtime conflict bags across `rs/moq-ffi` and active language wrappers (`py/`, `cpp/`, `c/`; keeping frozen `swift/`, `kt/`, and `go/` compiling):

1. **Explicit `MoqSessionOrigins` (ending silent loopback on client and server)**: replace `(publish, consume)` on `MoqClientConfig`, `MoqServerConfig`, and `MoqRequest::accept` (which currently share `crate::origin::resolve_pair` and silently create one shared loopback origin when both are `None`) with `MoqSessionOrigins::{Separate { publish, consume }, Shared { origin }}`, defaulting to `Separate { publish: None, consume: None }` (never silent loopback, consistent across client and server).
2. **`MoqBound` enum (replacing every `*_unlimited` pair)**: replace `(timeout, timeout_unlimited)`, `(idle_timeout, idle_timeout_unlimited)`, and `MoqBackoff`'s `(max, max_unlimited)` (and delete the runtime `bound(...)` conflict validator at `rs/moq-ffi/src/session.rs:213-223`) with `MoqBound::{Default, Duration { value: Duration }, Unlimited}` (coordinating with [reconnect-mode-enum](/quest/0.23/reconnect-mode-enum.md)).

Non-goals: turning `MoqClientTls` into clunky nested C/C++ tagged unions (`MoqTlsTrust` / `MoqTlsIdentity` were deliberately dropped so flat ergonomic TLS options stay clean in C/C++/Python wrappers), or patching retiring `rs/libmoq`.

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ graduate from a spike into a settled, lean `0.23.0` implementation quest keeping `MoqSessionOrigins` (ending silent loopback across client and server) and `MoqBound` (replacing all `*_unlimited` pairs including `MoqBackoff.max_unlimited`), while **dropping** `MoqTlsTrust`/`MoqTlsIdentity` tagged unions (which are clunky in C/C++ generated bindings) and removing the dead reference to retired `ffi-drop-niche-client-knobs` (rejected: shipping nested C/C++ TLS tagged unions; leaving silent loopback and `*_unlimited` conflict bags in `0.23.0`).

Steps:

1. **Replace origin and bound conflict bags (`rs/moq-ffi/src/session.rs`, `rs/moq-ffi/src/server.rs`, `rs/moq-ffi/src/origin.rs`)**:
   - Add `MoqSessionOrigins::{Separate { publish: Option<Arc<MoqOriginProducer>>, consume: Option<Arc<MoqOriginProducer>> }, Shared { origin: Arc<MoqOriginProducer> }}` (defaulting to `Separate { publish: None, consume: None }`), apply it across `MoqClientConfig`, `MoqServerConfig`, and `MoqRequest::accept`, and update `crate::origin::resolve_pair` so client and server share one consistent rule with zero silent loopback.
   - Add `MoqBound::{Default, Duration { value: Duration }, Unlimited}` and replace `(timeout, timeout_unlimited)`, `(idle_timeout, idle_timeout_unlimited)`, and `MoqBackoff`'s `(max, max_unlimited)`, deleting `fn bound(...)`.
2. **Update language wrappers (`py/`, `cpp/`, `c/` active; `go/`, `swift/`, `kt/` compile-compat)**:
   - Update active wrappers (`py/moq-rs`, `cpp/moq`, `c/moq`) with clean idiomatic constructors/defaults per `AGENTS.md` Cross-Package Sync.
   - Apply minimal compile-compatibility updates to frozen `swift/`, `kt/moq`, and `go/wrapper` so their builds and interop suites stay green.
3. **Verify & document**:
   - Add tests verifying default `Separate { publish: None, consume: None }` never loops back on client or server, `Shared` shares cleanly, and `MoqBound` handles `Default`/`Duration`/`Unlimited`.
   - Mark the PR title with `!`, document breaking migrations under `## Impact` for `MIGRATE.md`, and run `just check` and `just test interop --all`.

Public API: breaking in `moq-ffi` and active SDK wrappers (`py/`, `cpp/`, `c/`; compile-compat updates in frozen `swift/`, `kt/`, `go/`). Wire: none.

## Related

- [Replace reconnect::Config.once with an explicit Mode enum](/quest/0.23/reconnect-mode-enum.md) - sibling `0.23` `moq-ffi` reconnect config enum cleanup
