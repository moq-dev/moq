# [S] Carry Implementation parameter in a Kixel link's SETUP

## Goal

A `kixel-00-wip` link carries each end's Implementation string to `peer_implementation` and to the relay's auth request, as `moq-lite-07` does.

Boundaries and non-goals: unpublished `kixel-00-wip` wire addition only (`phase = "additive"`, `just api-diff --deny` passes); no JS `@kixel/net` work yet (deferred to `0.23` in [js-kixel-net](/quest/0.23/kixel-net/js-kixel-net.md)); no FFI changes.

## Plan

Follow-up to [moq-dev/moq#13471](https://github.com/moq-dev/moq/pull/13471). Today `kixel-00-wip`'s `SETUP` has no Implementation parameter, so `rs/moq-net/src/lite/link.rs:349` hardcodes `implementation: None` and `rs/moq-relay/src/auth.rs:1388-1410` leaves `moq_auth::Request::implementation` (and the connection log span's `implementation` field at `rs/moq-relay/src/connection.rs:440`) empty.

### 1. Wire format and draft (`drafts/draft-lcurley-kixel.md`, `rs/kixel-net/src/wire/setup.rs`)

- Allocate the next free `SETUP` parameter ID `0x8` (`Implementation`; IDs `0x1`–`0x7` are in use at `rs/kixel-net/src/wire/setup.rs:8-14` and `drafts/draft-lcurley-kixel.md:382`). Existing `kixel-00-wip` peers ignore unknown `SETUP` parameters per `drafts/draft-lcurley-kixel.md:81` (`## Growth`).
- Document and enforce a length bound well above real product-token chains (where `drafts/draft-lcurley-moq-lite.md:527` specifies no explicit cap): `UTF-8 to the end, at least one and at most 1,024 bytes` (`MAX_IMPLEMENTATION = 1024`), carrying informational space-separated `name/version` tokens; absent means none; empty, invalid UTF-8, or length over 1,024 bytes fails decode with `PROTOCOL_VIOLATION`.
- Update `drafts/draft-lcurley-kixel.md`: add `0x8` Implementation to the `SETUP` parameter table (`:382`) and add a changelog bullet under `## kixel-00 (in progress)`.
- Update `wire::Setup` (`rs/kixel-net/src/wire/setup.rs`): add `pub implementation: Option<String>`, encode `0x8` when `Some`, decode and validate UTF-8 plus `1..=MAX_IMPLEMENTATION`, and include `implementation` in `Debug`.

### 2. Link config and peer (`rs/kixel-net/src/link/mod.rs`)

- Add `pub implementation: Option<String>` to `link::Config` (`#[non_exhaustive]`, `rs/kixel-net/src/link/mod.rs:138`) and `pub fn with_implementation(mut self, implementation: impl Into<String>) -> Self` (mapping an empty string to `None` so empty omits the parameter, matching `moq_net::Client::with_implementation("")`).
- Validate in `Config::check` (`rs/kixel-net/src/link/mod.rs:249`): reject `Some(s)` when `s.is_empty()` or `s.len() > MAX_IMPLEMENTATION` with `Error::Invalid` so oversized or invalid configs fail cleanly at link start.
- Copy `self.implementation.clone()` in `Config::setup` (`rs/kixel-net/src/link/mod.rs:272`).
- Add `pub implementation: Option<String>` to `link::Peer` (`#[non_exhaustive]`, `rs/kixel-net/src/link/mod.rs:299`), populated in `Peer::new`.

### 3. Wire through `moq-net` (`rs/moq-net/src/link.rs`, `rs/moq-net/src/lite/link.rs`)

- Add `pub fn with_implementation(mut self, implementation: impl Into<String>) -> Self` on `moq_net::link::Service` (forwarding to `self.client.with_implementation(implementation)`, additive).
- In `moq_net::link::Service::config` (`rs/moq-net/src/link.rs:152`): set `config.implementation = self.client.implementation()`, which defaults to `Some(moq_net::IMPLEMENTATION)`, honors explicit overrides, and returns `None` when configured empty `""`. Outgoing links dialed via `moq_tokio::link::Services::start` (`moq_net::link::Service::from(moq.clone())`) inherit `connect.implementation` automatically.
- In `rs/moq-net/src/lite/link.rs:349` (`setup(peer: &Peer)`): replace `implementation: None` with `implementation: peer.implementation.clone()`, feeding `PeerSetup` and `Session::peer_implementation()`.

### 4. Wire through `moq-relay` (`rs/moq-relay/src/auth.rs`, `kixel.rs`, `incoming.rs`, `uring.rs`)

- In `auth::request_for_link` (`rs/moq-relay/src/auth.rs:1388-1410`): set `out.implementation = peer.implementation.clone()` and update its stale doc comment (`"It declares no role."`). This populates both `moq_auth::Request::implementation` and the connection tracing span (`rs/moq-relay/src/connection.rs:440`) on both Tokio and `io_uring` listeners.
- Pass the relay's resolved `listen.implementation` (default `moq-relay/<ver> moq-net-rs/<ver>`, operator override, or `""` to omit, from `rs/moq-relay/src/config.rs:660-665`) into `kixel::Terms::new` (`rs/moq-relay/src/kixel.rs:321`) so accepted `kixel-00-wip` links on both Tokio (`incoming.rs:328`) and `io_uring` (`uring.rs:1091`) advertise the relay's implementation rather than falling back to bare `moq-net-rs/<ver>`.

### 5. Verification

- Unit tests in `rs/kixel-net` for `SETUP` `0x8` encode/decode round-trip, empty/non-UTF-8/oversized (`> 1,024` bytes) rejection, and `Config::check` validation.
- Integration tests in `rs/moq-net` (`tests/integration/implementation.rs`) and `rs/moq-relay` (`tests/integration/implementation.rs`) over `kixel-00-wip` links: default implementation, custom override, empty-string omission, oversized-implementation rejection, `Session::peer_implementation()` on both ends, and `moq_auth::Request::implementation` on both edge and cluster dials.
- Run `just check`, `just api-diff --deny`, `just drafts check`, and `bun run --cwd doc test`.

Public API: additive `implementation` field on `#[non_exhaustive]` `kixel_net::link::{Config, Peer}`, `Config::with_implementation`, and `moq_net::link::Service::with_implementation` (`just api-diff --deny` passes). Wire: new optional `SETUP` parameter `0x8` on unpublished `kixel-00-wip` (`drafts/draft-lcurley-kixel.md`).

- Maintainer: ✅ Cap `kixel-00-wip` `SETUP` parameter `0x8` (`Implementation`) at `1..=1024` UTF-8 bytes and forbid empty on the wire, failing `Config::check` if oversized while `Config::with_implementation("")` still omits the parameter (rejected: matching `moq-lite-07`'s 65,535-byte `SETUP` cap and accepting empty on decode; capping on the wire while silently omitting an oversized local name instead of failing link start).

## Closes

- [#13475](https://github.com/moq-dev/moq/issues/13475)

## Related

- [moq-dev/moq#13471](https://github.com/moq-dev/moq/pull/13471) - added MoQ over `kixel-00-wip` links
- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - promotes `[kixel]` to default-on in `0.23`
- [Implement @kixel/net and @moq/net over kixel-00-wip in JS](/quest/0.23/kixel-net/js-kixel-net.md) - JS link implementation in `0.23` should carry `SETUP` parameter `0x8` too
