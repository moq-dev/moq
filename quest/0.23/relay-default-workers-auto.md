# [S] Default moq-relay runtime.workers to auto on Linux

## Goal

Unset `runtime.workers` in `moq-relay` defaults to `"auto"` (one per-core `SO_REUSEPORT` worker) on Linux and stays `"shared"` off Linux, while `"shared"` remains accepted as the explicit opt-out and `auto` still falls back to `"shared"` when no QUIC listener, a QUIC-LB server ID, or (once [external sockets](/quest/0.23/embedder-slots/external-sockets.md) lands) a single pre-bound external QUIC socket is configured.

Boundaries and non-goals: keep the `auto` fallback to `"shared"` (no QUIC listener, `[listen.lb] id`, or a single external QUIC socket without `io_uring`), worker metrics, and explicit `tokio-shared` benchmark row already on `main`; do not silently fall back to `"shared"` when a Linux host refuses reuseport steering (fail loud at startup and document `"shared"` in `MIGRATE.md`).

## Plan

Decided 2026-12-25 (maintainer, [PR #13754](https://github.com/moq-dev/moq/pull/13754)):

- ✅ Keep `"shared"` as the Linux default in `0.22.x` so patch upgrades on hosts refusing reuseport steering do not break startup, and flip unset `runtime.workers` to `"auto"` on Linux in `0.23` (rejected: silent runtime fallback to `"shared"` when steering is refused; breaking `0.22.x` patch upgrades).

### Code context

Commit `60589e8814` ([PR #13754](https://github.com/moq-dev/moq/pull/13754)) restored `"shared"` from [PR #12880](https://github.com/moq-dev/moq/pull/12880) across 8 files while keeping the `auto` fallback logic, worker task metrics, and explicit `tokio-shared` benchmark rows on `main`.

### Approach

1. **Flip the Linux default (`rs/moq-relay/src/runtime.rs`)**:
   - Move `#[default]` on `Workers` to `#[cfg_attr(target_os = "linux", default)] Auto` and `#[cfg_attr(not(target_os = "linux"), default)] Shared`.
   - Restore platform-gated `#[cfg_attr(target_os = "linux", usage(default = "auto"))]` and `#[cfg_attr(not(target_os = "linux"), usage(default = "shared"))]` on `Config::workers`, update doc comments (including `runtime.io_uring` and `Workers`), and update the `workers_spellings` test.
2. **Update config validation, handoff docs, and integration tests**:
   - `rs/moq-relay/src/config.rs`: update `Config::runtime` doc comment and unit tests (`runtime.pin`, `runtime.io_uring`, `handoff.socket`, and `auto_workers_settle_on_what_the_relay_serves`) so unset `runtime.workers` resolves to `Auto` on Linux (falling back to `Shared` for stream-only relays, QUIC-LB relays, and if [external sockets](/quest/0.23/embedder-slots/external-sockets.md) has already landed, a single pre-bound external QUIC socket without `io_uring`, while explicit `Workers::Count(_)` or `runtime.io_uring = true` still fails loud) and refuses `pin`/`handoff.socket` when `workers = "shared"` is set explicitly.
   - `rs/moq-relay/src/handoff.rs`: update `Config::socket` doc comment to state it refuses `runtime.workers = "shared"`.
   - `rs/moq-relay/tests/integration/runtime_workers.rs`: verify default (unset) workers serve QUIC on Linux alongside explicit `Workers::Shared`, `Workers::Count`, QUIC-LB fallback, and stream-only fallback.
3. **Update NixOS module, packaging, and operator docs**:
   - `nix/modules/moq-relay.nix` (around `:199` and `:362`): drop `MOQ_RUNTIME_WORKERS = lib.mkDefault "auto";` from the `cfg.handoff` block and restore the `handoff` option description (noting `"Not with MOQ_RUNTIME_WORKERS=shared"`).
   - `doc/bin/relay/config.md`: document `"auto"` as the Linux default under `[runtime]` and `[handoff]`, with `"shared"` as the opt-out for hosts refusing reuseport steering and off-Linux default.
   - `doc/setup/prod.md:66` and `packaging/moq-relay/handoff.conf:3`: remove the "set `[runtime] workers` to `auto`" step from handoff instructions and note instead that handoff refuses `"shared"`.
4. **Add migration entry (`rs/moq-relay/MIGRATE.md`)**:
   - Document under `0.22 -> 0.23` that unset `runtime.workers` now defaults to `"auto"` on Linux (one per-core `SO_REUSEPORT` worker), that `moq_relay::runtime::Workers::default()` is `Workers::Auto` on Linux, and that hosts refusing reuseport steering fail at startup until `[runtime] workers = "shared"` (`--runtime-workers shared` / `MOQ_RUNTIME_WORKERS=shared`) is set.
5. **Verification**:
   - Run `just check` and `just ci`, and verify on Linux that `moq-relay` opens one UDP socket per core with `runtime.workers` unset and one socket with `workers = "shared"`.

Public API: breaking (`moq_relay::runtime::Workers::default()` changes from `Shared` to `Auto` on Linux; unset `runtime.workers` fails at startup on Linux hosts refusing reuseport steering; PR title marks `!`). Wire: none.

## Closes

- [#13744](https://github.com/moq-dev/moq/issues/13744)

## Related

- [Externally bound listener sockets for moq-tokio, moq-uring, and moq-relay](/quest/0.23/embedder-slots/external-sockets.md) - sibling `0.23` quest; unset/`auto` workers settle to `Shared` for a single external QUIC socket
- [PR #13754](https://github.com/moq-dev/moq/pull/13754) - restored `"shared"` for `0.22.x` and settled the `0.23` flip
- [PR #12880](https://github.com/moq-dev/moq/pull/12880) - original Linux `"auto"` default implementation
