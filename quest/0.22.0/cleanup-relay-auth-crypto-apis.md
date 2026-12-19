# [M] Clean up unpublished relay, auth, tokio, and crypto APIs

## Goal

Before the `0.22.x` patch cut, consolidate `Cluster::outbound_links` into `Cluster::peers()`, delete unused `moq_relay::auth::Codes`, remove `reqwest::header::HeaderMap` from `moq_auth::Client::set_trace_context`, encapsulate `moq_relay::cluster::PeerLink` fields, deprecate `moq_relay::stats::Config::enabled`, drop the speculative `--quic-address-discovery` CLI/TOML knob, and unify `moq_crypto`'s `build_manual`/`load_manual` methods, without touching `moq_relay::Config`'s `Programmatic` fields used by `moq.pro`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit):
- ✅ Add `pub observed_address: Option<SocketAddr>` to `moq_relay::cluster::PeerState` and delete redundant `OutboundLink`, `Cluster::outbound_links`, and `Cluster::outbound_links_changed` ([moq-dev/moq#11892](https://github.com/moq-dev/moq/pull/11892), zero callers in `moq` or `moq.pro`; `moq.pro` uses `Cluster::peers()` from [moq-dev/moq#12102](https://github.com/moq-dev/moq/pull/12102)) (rejected: keeping duplicate outbound-peer APIs).
- ✅ Delete `moq_relay::auth::Codes` and `auth::Config::codes` ([moq-dev/moq#12278](https://github.com/moq-dev/moq/pull/12278), zero callers in `moq` or `moq.pro`), keeping `moq_auth::refusal::Detail` (rejected: keeping closure-in-config `auth::Codes`).
- ✅ Reshape `moq_auth::Client::set_trace_context` ([moq-dev/moq#12116](https://github.com/moq-dev/moq/pull/12116)) to take plain trace strings or a small `TraceContext` struct instead of `&reqwest::header::HeaderMap` (rejected: leaking `reqwest` into `moq-auth`'s public API).
- ✅ Make `PeerLink` fields private with borrow accessors ([moq-dev/moq#10666](https://github.com/moq-dev/moq/pull/10666)/[moq-dev/moq#11748](https://github.com/moq-dev/moq/pull/11748)), mark `moq_relay::stats::Config::enabled` `#[deprecated]` ([moq-dev/moq#11832](https://github.com/moq-dev/moq/pull/11832)/[moq-dev/moq#12275](https://github.com/moq-dev/moq/pull/12275)), drop `--quic-address-discovery` / `MOQ_QUIC_ADDRESS_DISCOVERY` / `quic.address_discovery` from `moq-tokio` (`#11892`, keeping `kuic`'s transport capability), and unify `moq_crypto::tls::{Connect::build_manual, Listen::load_manual}` ([moq-dev/moq#12111](https://github.com/moq-dev/moq/pull/12111)) with `build`/`load` or a `Reload` option, leaving `moq_relay::Config`'s `Programmatic` shadow struct for `0.23` so `moq.pro` stays unbroken (rejected: refactoring `Programmatic` now; leaving these warts until `0.23`).

Steps:
- `rs/moq-relay/src/nodes.rs` & `cluster.rs`: add `pub observed_address: Option<SocketAddr>` to `PeerState` (updating serialization/docs and coordinating cleanly with `Cluster::peers()`), and delete `OutboundLink`, `Cluster::outbound_links`, `Cluster::outbound_links_changed`, and their tests.
- `rs/moq-relay/src/auth.rs` & `config.rs`: delete `auth::Codes`, `auth::Config::codes`, `Auth::with_codes`, and `Auth::session_error`'s `Codes` hook (and its entry in `Programmatic`); keep `moq_auth::refusal::Detail` and `Refusal::detail` intact.
- `rs/moq-auth/src/client.rs` & `rs/moq-relay`: replace `set_trace_context(&mut self, &reqwest::header::HeaderMap)` with a `reqwest`-free `TraceContext` struct (or `(&str, Option<&str>)` / builder `with_trace_context`), extracting `traceparent`/`tracestate` from HTTP headers inside `moq-relay` without cloning `reqwest::Client` unnecessarily.
- `rs/moq-relay/src/cluster.rs`: make `PeerLink`'s `publisher`, `subscriber`, `limits`, `stats` fields private and expose borrow accessors (`publisher(&self)`, `subscriber(&self)`, `limits(&self)`, `stats(&self)`), removing the destructuring footgun warning.
- `rs/moq-relay/src/stats.rs`: mark `Config::enabled` `#[deprecated(note = "use stats.mode = Mode::Full instead")]` (updating internal callers/tests with `#[allow(deprecated)]` where testing legacy compat).
- `rs/moq-tokio/src/quic.rs`: remove `--quic-address-discovery`, `MOQ_QUIC_ADDRESS_DISCOVERY`, `quic::Config::address_discovery`, `Resolved::address_discovery`, and `moq_tokio::quic::AddressDiscovery` (keeping `kuic`'s `AddressDiscovery::Auto` default behavior intact).
- `rs/moq-crypto/src/tls/mod.rs`: replace parallel `Connect::build_manual` / `Listen::load_manual` with a unified option or builder (for example `Connect::with_reload` / `Listen::with_reload` or an additive reload trigger field on `Connect`/`Listen`) so `build()` / `load()` stay the single entrypoints.
- Verify `just api-diff --deny --changed=origin/release rust` passes cleanly.

Public API: cleans up unpublished additions across `moq-relay`, `moq-auth`, `moq-tokio`, and `moq-crypto`, and deprecates `moq_relay::stats::Config::enabled`. Wire: none.

## Related

- [Drop legacy stats.enabled from moq-relay](/quest/0.23/relay-drop-stats-enabled.md) - removes deprecated `stats.enabled` in `0.23`
- [Move moq_relay::Config programmatic hooks onto a builder](/quest/0.23/relay-programmatic-builder.md) - cleans up the `Programmatic` shadow struct in `0.23`
