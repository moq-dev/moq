# [M] Group CLI and relay help, enrich startup errors, and default sub-listener TLS certs

## Goal

Make `moq` and `moq-relay` `--help` scannable by grouping flags under
`help_heading` with common flags first and a short `-h`, enrich startup errors
to name the failing config file path, bind address, or TLS flag, hide the
load-balancer and preferred-address flags from `moq` help while keeping them
working, and default `web.https` and `cluster.listen` certificate/key pairs to
`listen.tls` without ever defaulting the cluster root CA.

Non-goals: removing CLI flags or changing boolean flag syntax (deferred to
[Remove hidden LB/preferred-address flags from moq and unify CLI/relay boolean flags](/quest/0.23/cli-relay-flag-cleanup.md)),
or defaulting `cluster.listen.root` from `listen.tls.root`.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` for `#12954`):
- ✅ Split `#12954` into this additive `0.22.x` quest (grouped `--help` / short
  `-h`, startup error context, hiding LB/preferred-address flags in `moq`, and
  defaulting `web.https` + `cluster.listen` cert/key to `listen.tls`) plus the
  `0.23` breaking cleanup quest (rejected: deferring the whole issue to `0.23`;
  dropping the `0.23` breaking cleanup).
- ✅ Never default `cluster.listen.root` from `listen.tls.root`: the cluster
  root CA decides who may join as a cluster peer, so inheriting the public
  listener's client CA could admit ordinary clients.

Steps:
- **Grouped `--help` and short `-h`**:
  - Today `help_heading` is used only at `rs/moq-cli/src/args.rs:524,561`,
    `moq-relay`'s `Config` (`rs/moq-relay/src/config.rs:27-160`) opens with 12
    `--limits-*` flags before `--listen`, and `moq`'s `MoqSide`
    (`rs/moq-cli/src/args.rs:515-563`) buries `--broadcast` ~460 lines down.
  - Organize `moq` and `moq-relay` flags with `usage_rs` `help_heading` (and
    `#[usage(flatten, help_heading = "...")]`) so common flags come first and
    headings appear in the order `Connect`, `Listen`, `Auth`, `Cluster`,
    `Tuning` (grouping limits, QUIC, runtime, cache, stats, handoff, web, and
    internal flags cleanly under those headings).
  - Mark advanced/tuning flags with `#[usage(hide_short_help)]` so `-h` stays
    concise and lists only common flags while `--help` keeps the full reference.
- **Hide relay-only listen flags in `moq`**:
  - Hide the five `--listen-lb-*` (`rs/moq-tokio/src/listen.rs:1084-1161`) and
    two `--listen-preferred-*` (`rs/moq-tokio/src/listen.rs:208-228`) flags from
    `moq` help (`rs/moq-cli/src/args.rs:549`) while keeping them parsing and
    working in `0.22.x` and keeping them visible in `moq-relay`
    (`rs/moq-relay/src/config.rs:34`).
  - Because `usage_rs` does not support `hide` on `#[usage(flatten)]` and
    `moq_tokio::listen::Config` has public fields that cannot break in `0.22.x`,
    hide those seven flags on the `moq-cli` side (for example via a CLI-local
    listener args struct or an additive hidden-flag wrapper) without altering
    `moq-relay`'s help or breaking `moq_tokio::listen::Config`.
- **Startup error context**:
  - Config file path: wrap `std::fs::read_to_string(path)` and
    `toml::from_str` in `Config::merge` (`rs/moq-relay/src/config.rs:347-351`)
    with `.with_context` naming `path`.
  - Bind addresses: include the socket address in `rs/moq-relay/src/web.rs:391,400`
    (HTTP and HTTPS listeners), `rs/moq-relay/src/internal.rs:189` (internal
    listener), and audit remaining CLI/relay TCP/UDP bind wrappers (such as
    `rs/moq-cli/src/web.rs:87`, `rs/moq-cli/src/hls.rs:365`,
    `rs/moq-cli/src/webrtc.rs:144`, `rs/moq-relay/src/relay.rs:367,373`, and
    `rs/moq-cli/src/main.rs:135`) so every bind failure names the address
    without changing `moq_tokio::quic::Error::BindSocket`'s `0.22` enum shape.
  - TLS flags: keep the shared `moq_crypto::tls::Error::{NoCertSource, CertKeyCountMismatch}`
    messages (`rs/moq-crypto/src/tls/mod.rs:136,141`) neutral (for example
    `"must provide at least one certificate/key pair or generate entry"` and
    `"certificate and key counts differ"`) because `ServeCerts::load_certs` is
    shared by `moq-relay`, `moq --listen`, `moq export hls` (`--hls-tls-*`,
    where `rs/moq-cli/src/hls.rs:138-152` refuses `--listen-tls-*`),
    `cluster.listen` (`--cluster-listen-*`), and library embedders. Attach the
    caller's exact flag names as error context at each CLI/relay call site
    (`--listen-tls-cert`/`--listen-tls-key`/`--listen-tls-generate`,
    `--hls-tls-*`, `--cluster-listen-*`, and `--web-https-*`).
- **Default `web.https` and `cluster.listen` cert/key to `listen.tls`**:
  - `web.https` (`rs/moq-relay/src/web.rs:254-275,385-387,675-693`,
    `rs/moq-relay/src/relay.rs:349-358`): when `web.https.listen` is set and
    `web.https.cert`, `web.https.key`, and `web.https.resolver` are all unset,
    inherit `listen.tls`'s cert/key (and handle `listen.tls` with only one half
    or empty failing cleanly with a message naming both `web.https` and
    `listen.tls`). Keep partial `web.https.cert` without `web.https.key` (or
    vice versa) failing loudly. Update `packaging/moq-relay/relay.toml:20-25`
    (and check `demo/relay/prod.toml` / `doc/bin/relay/config.md`) so the
    packaged config stops repeating `cert` and `key` under `[web.https]`.
  - `cluster.listen` (`rs/moq-relay/src/cluster/listen.rs:71-83,111-170`,
    `rs/moq-relay/src/config.rs:584`, `rs/moq-relay/src/relay.rs:266`): when
    `cluster.listen.bind` is set and both `cluster.listen.cert` and
    `cluster.listen.key` are empty, inherit `listen.tls.cert` and
    `listen.tls.key` (keep partial `cert`/`key` failing loudly, and fail if
    neither `cluster.listen` nor `listen.tls` provides a pair). **Keep
    `cluster.listen.root` strictly required with no fallback to
    `listen.tls.root`.** Preserve explicit `cluster.listen.{cert,key,root}`
    unchanged for embedders such as `moq-dev/moq.pro`.

Test:
- Snapshot/assert `--help` heading order (`Connect`, `Listen`, `Auth`,
  `Cluster`, `Tuning`) and short `-h` line count/flag set on both `moq` and
  `moq-relay`, plus that `--listen-lb-*` and `--listen-preferred-*` are absent
  from `moq --help` / `moq -h`, still parse in `moq`, and remain visible in
  `moq-relay --help`.
- Verify startup error messages for a missing/invalid config file path, busy
  HTTP/HTTPS/internal/QUIC bind ports, and missing TLS cert/key flags.
- Verify `web.https` and `cluster.listen` inherit `listen.tls` cert/key when
  unset, reject partial overrides, and reject `--cluster-listen` without
  `--cluster-listen-root` even when `--listen-tls-root` is set.

Public API: additive/behavior-only (no breaking Rust API, CLI flag, or config
changes; existing explicit `web.https` and `cluster.listen` configs stay valid).
Wire: none.

## Related

- [Remove hidden LB/preferred-address flags from moq and unify CLI/relay boolean flags](/quest/0.23/cli-relay-flag-cleanup.md) - `0.23` breaking follow-up that owns closing `#12954`
