# [M] Add moq_auth::guard for non-MoQ gateway admission and lease lifecycle

## Goal

Extract and generalize the gateway lease-enforcement core currently living inside `moq-relay` (`moq_relay::auth::Lease::gateway`) into a reusable `moq_auth::guard` module in `rs/moq-auth/`, adding walkable path validation, explicit gateway capability checking, HTTP-semantic denial mapping, and a `Guard::hold(fut)` helper that handles revalidation narrowing, expiry, and `end` reporting, so both relay-embedded and standalone non-MoQ protocol gateways (RTMP, SRT, HLS, WebRTC, and custom HTTP gateways) share one single grant-enforcement core without pulling in `moq-relay` or duplicating auth plumbing.

Non-goals: changing the `moq-auth` HTTP/JSON wire contract (`Request`, `Grant`, `Refusal`), breaking `moq_relay::auth`'s public API, or embedding protocol-specific RTMP/SRT/HLS request parsers inside `moq-auth`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Add `moq_auth::guard` in `rs/moq-auth/` (`0.22.x`) with `Admitter`, `Guard`, `Capabilities`, `Denied` (HTTP-semantic status + safe client message), walkable path validation, strict grant capability checking (`root`, `mounts`, `link`, `rate`), and `Guard::hold(fut)` with `end` reporting, paired with a sibling quest for protocol-gateway embedder polish ([Polish protocol-gateway embedder seams in moq-srt, moq-rtmp, and moq-hls](/quest/0.22.x/gateway-embedder-seams.md)) (rejected: guard only; gateway polish only).

Verified state on `main` (`7ae570519b`):
- `rs/moq-auth/src/lib.rs`: exports `Client` (behind `client` feature), `Request`, `Grant`, `Refusal`, `lease::{Producer, Consumer}`, `path`, and `tier`, but provides no reusable gateway admission or lease-enforcement wrapper.
- `rs/moq-relay/src/auth.rs:498-765` and `rs/moq-relay/src/auth/issue.rs`: `moq-relay` already provides a public `moq_relay::auth::Lease::gateway(path, consumer, limits)`, `Lease::ended()` (via `gateway_ended` at lines 658-747, which watches `lease::Consumer::changed()`, checks `root`/`mounts`/`exclude_hidden`/`link`/`caps` and `covered_by` -> `Narrowed`, and enforces `grant.deadline()` via `kio::clock::sleep_until`), `Lease::close(reason, bytes)`, and `auth::Error` (with HTTP status / `SessionError` mapping).
- However, because `Lease::gateway` lives inside `moq-relay`, standalone non-relay gateways (`kixel-ai/kixel.ai`'s `rs/kixel-connector/src/auth.rs`) cannot use it without pulling in the entire relay crate, and even relay-adjacent gateways (`moq-dev/moq.pro`'s `rs/edge/src/gateway.rs`, which calls `RelayLease::gateway` at line 484) still duplicate walkable path checks, direction/scope and capability pre-checks, `Refusal`/error -> client-safe HTTP-semantic denial mapping, and `select!`/close lifecycle boilerplate around it.

Implementation guidance:
- **New module `rs/moq-auth/src/guard.rs` (gated on `#[cfg(feature = "client")]` or `#[cfg(feature = "async")]` where appropriate so `no-default-features` builds stay lean; expose under `pub mod guard;` in `rs/moq-auth/src/lib.rs`)**:
  - **`Capabilities`**: explicit bit/struct declaration of which `Grant` features a gateway actually enforces (e.g. `mounts`, `link`, `rate`, `hidden`, `root_rewrite`, defaulting conservatively to enforcing only what the gateway declares). Any grant returned by the auth server that requires an unsupported capability is refused fail-closed (never silently ignored), emitting a clean denial and reporting `end`.
  - **Path validation**: validate requested broadcast/resource paths as walkable `moq_net::Path` values (rejecting empty/malformed segments and enforcing `Grant` publish/subscribe prefix + `hidden` path rules consistently with `moq-relay`, including composing `Grant::root` cleanly).
  - **`Denied`**: typed denial value carrying an HTTP-semantic status category (`BadRequest`, `Unauthorized`, `Forbidden`, `TooManyRequests`, `Unavailable`, etc., matching `moq_auth::Refusal` and `moq_net::SessionError` semantics without forcing callers to match on raw errors) plus a redacted, client-safe message and optional `retry_after: Option<Duration>`. Provide clean `Display` and conversions/helpers so HTTP, RTMP, SRT, and WebRTC gateways map `Denied` directly to their wire rejection codes.
  - **`Admitter` and `Guard`**:
    - `Admitter` wraps a `moq_auth::Client` (or pluggable static/in-process grant decider for tests and `--auth-public` gateways) plus `Capabilities` and gateway product token.
    - `Admitter::admit(request)` runs `connect` admission, validates the path and `Grant` against `Capabilities`, checks publish/subscribe authorization for the requested path, and returns `Result<Guard, Denied>`.
    - `Guard` owns the active `lease::Consumer` (and resolved `Grant`, effective `Path`, `Tier`, and `Rate`), exposes read accessors, and provides `Guard::hold(fut)` which drives the full gateway lease loop (matching `moq_relay::auth::Lease::gateway_ended` at `rs/moq-relay/src/auth.rs:658-747`):
      - Watch `lease::Consumer::changed()` on every revalidation, re-running `Grant::validate()`, path/direction coverage (`covered_by`), `root`/`mounts`/`exclude_hidden`/`link` immutability checks, and `Capabilities` checks, ending the session as `lease::Reason::Narrowed` (or unenforced capability) whenever a refreshed grant narrows or exceeds gateway capabilities.
      - Enforce `grant.deadline()` (`expires`) directly via `kio::clock::sleep_until` in a biased `select!` alongside `changed()`, so `lease::Consumer::fixed` leases (which have no HTTP driver task) expire on time too.
      - Race `fut` against lease end, drop `fut` cleanly on revocation/narrowing/expiry, and guarantee `Event::End` reporting via `consumer.close(...)` on normal completion, error, revocation, narrowing, expiry, or cancellation.
- **Single source of truth with `moq-relay` (`rs/moq-relay/src/auth.rs`)**:
  - Do NOT maintain two independent grant-enforcement implementations: have `moq_relay::auth::Lease::gateway` (and its `gateway_ended` / refusal-mapping helpers) delegate to or share the canonical enforcement logic moved into `moq_auth::guard`, while keeping `moq_relay::auth::Lease`'s existing public signature intact in `0.22.x` so `just api-diff --deny` stays clean.
- **Tests & docs**:
  - Add thorough unit tests in `rs/moq-auth/src/guard/` covering: walkable path rejection, strict capability rejection (`mounts`, `link`, `rate`, `hidden`), `Refusal` -> `Denied` status and redaction (internal auth server errors never leak to clients), `Guard::hold` ending promptly on revalidation narrowing (e.g. path narrowed, `root`/`mounts`/`link` changed, or unsupported `rate` added on revalidate), `Guard::hold` enforcing `expires` on `Consumer::fixed` leases, guaranteed single `Event::End` reporting, and static-grant / HTTP-client admission paths.
  - Document in `rs/moq-auth/src/lib.rs` and `doc/lib/rs/moq-auth.md` (if present) and verify `just api-diff --deny` passes cleanly.
- **Downstream follow-ups**:
  - Once released, `moq-dev/moq.pro` (`rs/edge/src/gateway.rs`) and `kixel-ai/kixel.ai` (`rs/kixel-connector/src/auth.rs`) can replace their bespoke gateway admission and lease-holding wrappers with `moq_auth::guard`.

Public API: additive (`moq_auth::guard::{Admitter, Capabilities, Denied, Guard}`). Wire: none.

## Related

- [Polish protocol-gateway embedder seams in moq-srt, moq-rtmp, and moq-hls](/quest/0.22.x/gateway-embedder-seams.md) - companion `0.22.x` gateway embedder ergonomics
- [Move moq_relay::Config programmatic hooks onto a builder and simplify tls::Listen client auth](/quest/0.23/relay-programmatic-builder.md) - `0.23` relay embedding improvements
- [moq-auth embedded transport](/quest/0.23/auth-embedded-transport.md) - `0.23` in-process auth transport work
