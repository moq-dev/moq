# [S] Remove hidden LB/preferred-address flags from moq and unify CLI/relay boolean flags

## Goal

Remove the seven relay-only load-balancer and preferred-address flags from the
`moq` CLI (keeping them on `moq-relay`) and unify boolean flag forms across
`moq` and `moq-relay` so every boolean flag follows one consistent CLI grammar
and help rendering.

Non-goals: removing `--listen-lb-*` or `--listen-preferred-*` from `moq-relay`
or `moq-tokio`'s relay listener path, or changing `cluster.listen.root`
requirements.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` for `#12954`):
- ✅ Include both `0.23` breaking items (removing the hidden
  `--listen-lb-*` and `--listen-preferred-*` flags from `moq` and unifying
  boolean flag forms across CLI and relay) in this `0.23` quest (rejected:
  dropping the `0.23` breaking items).

Steps:
- **Remove relay-only listen flags from `moq`**:
  - Drop `--listen-lb-id`, `--listen-lb-nonce`, `--listen-lb-forward-bind`,
    `--listen-lb-forward-key`, `--listen-lb-forward-peers`,
    `--listen-preferred-v4`, and `--listen-preferred-v6` (plus their
    `MOQ_LISTEN_LB_*` and `MOQ_LISTEN_PREFERRED_*` env vars) from `moq`
    (`rs/moq-cli/src/args.rs:549`) while keeping them on `moq-relay`
    (`rs/moq-relay/src/config.rs:34`).
  - Now that `phase = "breaking"` allows structural changes in `moq-tokio` (decided 2026-12-28),
    replace the `0.22.x` hidden-flag shim in `moq-cli` and split relay-only
    `_relay` / LB / preferred-address fields cleanly off `moq_tokio::listen::Config`
    into a dedicated relay listener wrapper so `moq` never carries dead parser
    definitions and `moq_tokio::listen::Config` stays relay-agnostic (coordinating
    with [retire-private-cross-crate-features](/quest/0.23/retire-private-cross-crate-features.md)).
- **Unify boolean flag forms across `moq` and `moq-relay`**:
  - Today three inconsistent boolean CLI forms coexist across `moq`,
    `moq-relay`, `moq-tokio`, and `moq-crypto`:
    1. `Option<bool>` with `default_missing = "true", num_args = 0..=1, require_equals = true`
       rendering `--flag[=<BOOL>]` (`rs/moq-tokio/src/quic.rs:360-368,416-425`,
       `rs/moq-crypto/src/tls/mod.rs:483-493,560-570`,
       `rs/moq-tokio/src/websocket.rs:294-304`, `rs/moq-tokio/src/tcp.rs:47-57`).
    2. `bool` with `bool_value` rendering as a bare switch while also accepting
       `--flag=true`/`--flag=false` (`rs/moq-relay/src/web.rs:43-50`,
       `rs/moq-relay/src/stats.rs:64-71,134-135`,
       `rs/moq-relay/src/runtime.rs:41-42,53-59`,
       `rs/moq-relay/src/handoff.rs:70-78`,
       `rs/moq-relay/src/cluster/config.rs`).
    3. Plain `bool` without `bool_value` rejecting `=true`/`=false`
       (`rs/moq-cli/src/args.rs:851,984,1001,1313,1318,1420,1444`,
       `rs/moq-cli/src/fetch.rs:29`, `rs/moq-cli/src/announced.rs:21`, etc.).
  - Standardize every boolean flag across `moq` and `moq-relay` onto one
    consistent `usage_rs` form so bare `--flag`, `--flag=true`, and
    `--flag=false` behave and render identically across every boolean option
    without consuming a following positional argument, while keeping
    default-true flags (such as `--quic-gso`, `--quic-mtu-discovery`,
    `--connect-websocket-enabled`, `--web-ws`) overridable with `=false`.
- **Docs, migration, and tests**:
  - Update `rs/moq-cli/MIGRATE.md`, `rs/moq-relay/MIGRATE.md`,
    `rs/moq-tokio/MIGRATE.md`, and CLI/relay docs (`doc/bin/cli.md`, `doc/bin/cli/*.md`,
    `doc/bin/relay/config.md`).
  - Mark the PR with `!` and document the removed `moq` flags and unified
    boolean flag syntax under `## Impact`.
  - Add CLI parser tests verifying `moq` rejects the removed `--listen-lb-*` /
    `--listen-preferred-*` flags, `moq-relay` still accepts them, and every
    boolean flag across `moq` and `moq-relay` shares the unified form.

Public API: breaking CLI flag removal in `moq` (`--listen-lb-*`,
`--listen-preferred-*`), optional `moq_tokio::listen` config split, and
breaking boolean flag normalization across `moq` / `moq-relay`. Wire: none.

## Closes

- [#12954](https://github.com/moq-dev/moq/issues/12954)
