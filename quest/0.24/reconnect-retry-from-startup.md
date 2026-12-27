# [M] Expose retry_from_startup across moq-tokio, moq-ffi, and @moq/net

## Goal

Expose `moq_net::Reconnect::with_retry_from_startup` through `moq-tokio` (`connect::Config` / `Client`), `moq-ffi` (active bindings: Python, C++, and C; Go/Swift/Kotlin are frozen per `AGENTS.md`), and `@moq/net` `Connection` (`Backoff.retryFromStartup`), keeping `Dials` single-owner per connection, so long-lived daemons and streaming clients can retry startup dial failures through the built-in reconnect loop instead of wrapping `connect` in outer backoff loops.

Non-goals: allowing a single `Dials` queue to be re-claimed across multiple `Reconnect` policies (startup retry keeps one policy and one `Dials` queue alive across failed initial dials), replacing `once: bool` with `Mode` (covered by [Replace reconnect::Config.once with an explicit Mode enum](/quest/0.23/reconnect-mode-enum.md)), or changing the default fail-fast startup behavior (`retry_from_startup = false`).

## Plan

Punted from `0.22.x` 2026-12-26 (maintainer-requested backlog prune), overriding the deferral rejected below. It lands in either order with [the `Mode` enum](/quest/0.23/reconnect-mode-enum.md), whose `Redial` keeps `Backoff`.

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Expose `retry_from_startup` across `moq-tokio`, `moq-ffi` (+ all retained bindings), and `@moq/net` in `0.22.x` while keeping `Dials` single-owner per connection, and split dynamic `Addrs` updates into their own quest (rejected: deferring to `0.23`'s `Mode` enum; loosening `Dials` single-owner semantics).

Verified state on `main` (`7ae570519b`):
- `rs/moq-net/src/reconnect.rs:262-274, 485, 696-702, 1437-1448`: `Reconnect::with_retry_from_startup(self, retry: bool)` already exists and gates fail-fast via `!self.retry_from_startup && !self.established`. When `retry_from_startup = true`, `walk_failed` applies the same retry rule as after first establishment: `Verdict::Unusable` (unsupported scheme / invalid config) and `config.once` still end immediately, while `Verdict::Retry`, `Verdict::Busy`, and `Verdict::Settled` (peer refusals such as HTTP 401/404, which may clear when a service comes up or when `Tokens::set` / `Dials` supplies fresh credentials) back off and retry until `Backoff::timeout` expires or a `Dials` signer calls `Dial::fail`. Note `rs/moq-relay/src/cluster/link.rs` (`PeerLink::run`) already calls `.with_retry_from_startup(true)`.
- `rs/moq-net/src/reconnect/dials.rs:35-42`: `Dials` is single-owner per `Reconnect` policy; with `retry_from_startup = true`, the same policy stays alive across initial dial failures and asks `Dials::next` for fresh tokens on each retry with `Dial::failure` populated.
- `rs/moq-tokio/src/connect.rs`, `rs/moq-tokio/src/client.rs`, and `rs/moq-tokio/src/connection.rs`: neither `connect::Config` / `Backoff` nor `Client` exposes `retry_from_startup` yet (only `with_reconnect` / `with_restart`).
- `rs/moq-ffi/src/session.rs:20-73, 251-268`: `MoqClientConfig` and `MoqBackoff` have `once: bool` and retry pacing fields, but no `retry_from_startup` field.
- `js/net/src/connection/reload.ts:74-106`: `Backoff` documents fail-fast until a session is established (except `TooManyRequests`), with no opt-in `retryFromStartup` flag.

Implementation guidance:
- **Rust (`rs/moq-tokio/`)**:
  - Add an additive opt-in setting on `moq_tokio::connection::Backoff` (default `false`, e.g. `retry_from_startup: bool` with CLI/env/TOML plumbing where `Backoff` is parsed) and/or builder `Client::with_retry_from_startup(bool)` (keep `Backoff` struct literal compatibility in mind since `Backoff` is `#[non_exhaustive]` or check `just api-diff --deny` to ensure zero breaking diffs in `phase = "additive"`).
  - Forward the flag into `moq_net::Reconnect::with_retry_from_startup` in `rs/moq-tokio/src/connection.rs` without changing `Reconnect`'s state machine (preserving `PeerLink::run`). Clarify in `rs/moq-net/src/reconnect.rs:696` and `moq-tokio` docs that `retry_from_startup = true` uses post-establishment retry rules from the first dial: `Verdict::Unusable` (invalid config / unsupported scheme) and `once = true` still fail immediately, while `Verdict::Retry`, `Verdict::Busy`, and `Verdict::Settled` (peer refusals such as HTTP 401/404) back off and retry until `Backoff::timeout` expires or a `Dials` signer calls `Dial::fail` (so callers that want a startup deadline set `Backoff::timeout`, and callers with dynamic signers inspect `Dial::failure` to stop on terminal refusals).
  - Ensure `Connecting::established()` / `Connection` lifecycle and `Monitor` stay coherent while initial dials are retrying, and document how `retry_from_startup` interacts with `Dials` (each startup retry asks the same `Dials` queue with `Dial::failure` set, and failing a `Dial` stops startup retries immediately).
- **`moq-ffi` and active bindings (`rs/moq-ffi/`, `py/`, `cpp/`, `c/`)**:
  - Note `sh/api-diff` treats adding a field to an existing UniFFI record (`MoqBackoff` / `MoqClientConfig`) as breaking during `phase = "additive"`. If this lands during an additive phase, expose an additive setter/method on `MoqClient` (e.g., `set_retry_from_startup` / `with_retry_from_startup`) or add the record field only during a breaking phase (when `MoqBackoff` is already reshaped).
  - Update ergonomic wrappers and docs in active bindings only: Python (`py/moq-rs`), C++ (`cpp/moq`), and C (`c/moq`), keeping frozen `go/`, `swift/`, and `kt/` compiling without adding new wrapper APIs.
  - Run `just test interop --all`.
- **JS (`js/net/src/connection/reload.ts`, `js/net/api/index.api.md`)**:
  - Add optional `retryFromStartup?: boolean` (default `false`) to `Backoff`, mirroring Rust's exact semantics: when `true`, initial dial failures follow the same post-establishment retry rule documented in `reload.ts:86-93` (backing off and retrying until `Backoff.timeout` runs out or a `Dials` signer refuses the dial, while invalid config, `once`, or a refused GOAWAY redirect still stop immediately).
  - Keep page-hidden / offline browser throttling and `Backoff.timeout` intact.
  - Regenerate `js/net/api/index.api.md` via `just js fix`, and run `just api-diff --deny`.
- **Tests & docs**:
  - Add deterministic `kio` / `Manual` clock tests in `moq-tokio`, `moq-ffi`, and `@moq/net` covering: initial dial failure followed by recovery with `retry_from_startup = true`, default fail-fast preserved when `false`, `Verdict::Settled` / HTTP refusal retrying up to `Backoff::timeout` when `retry_from_startup = true` (and `Verdict::Unusable` failing fast), `Dials` receiving `Dial::failure` on startup retries and stopping when failed, and `once = true` taking precedence / rejecting invalid combinations cleanly.
  - Update `doc/lib/rs/moq-tokio.md`, `doc/lib/js/net.md`, and binding docs.
- **Downstream follow-ups**:
  - Once released, `moq-dev/moq.pro`, `kixel-ai/kixel.ai`, and `moq-dev/obs` can delete their outer startup-reconnect loops and custom `Dials` recreation wrappers.

Public API: additive (`retry_from_startup` on `moq-tokio`, additive setter on `moq-ffi` + active bindings during an additive phase or record field during a breaking phase, and `retryFromStartup?: boolean` on `@moq/net` `Connection` `Backoff`). Wire: none.

## Related

- [Replace reconnect::Config.once with an explicit Mode enum](/quest/0.23/reconnect-mode-enum.md) - folds `Backoff` (including `retry_from_startup`) under `Mode::Redial` in `0.23`
- [Design moq-tokio Connection live-state monitoring and explicit redial](/quest/0.23/tokio-connection-monitor-live-spike.md) - complementary `0.23` connection lifecycle controls
- [Design @moq/net Connection lifecycle controls](/quest/0.23/js-connection-controls-spike.md) - complementary `0.23` JS connection controls
