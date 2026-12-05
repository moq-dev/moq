# [S] moq's default provider seals QUIC packets per path

## Goal

moq depends on a rind-rustls release whose QUIC packet keys implement
rustls's per-path methods with RFC 10069 section 2.4's nonce, so kuic's
`multipath()` reports true for the provider
`moq_crypto::provider::provider()` installs when the process has none.
Path 0 sends the same bytes as today, and moq-crypto adds no public API.

## Plan

✅ Decided 2026-12-03
([maintainer](https://github.com/moq-dev/moq/pull/10465#issuecomment-7379505687)):
the nonce lives in rind-rustls behind
rustls's standard `quic::PacketKey::encrypt_in_place_for_path` and
`decrypt_in_place_for_path`, which
[packet-keys](/quest/m3/quic-multipath/packet-keys.md) dispatches to.
Rejected: PR 9897's `rs/moq-crypto/src/multipath.rs` wrapper and public
`moq_crypto::provider::per_path`, which
[moq-dev/moq#10465](https://github.com/moq-dev/moq/pull/10465) built and
now drops. That PR is this quest's and is reworked into the steps below.

- Bump `rind-rustls` to the release carrying the per-path methods.
- Show `multipath()` is true for `rind_rustls::default_provider()`, path 0
  is byte-identical across all three suites, and a non-zero path
  round-trips through kuic.
- Run `just test interop --all`, since every QUIC connection on the default
  provider gets the new keys.
- Count `endpoint_tls/*` against the merge-base: at most 1% over.

## Hosts

- linux - acceptance counts instructions under Valgrind and reads hardware counters through `perf_event_open`

## Waiting

- kixel-ai/rind: a rind-rustls release with the per-path methods ([kixel-ai/rind#1278](https://github.com/kixel-ai/rind/pull/1278) merged, then its release PR); check that the newest release's `src/quic.rs` defines `encrypt_in_place_for_path`, since a version number alone can predate the merge

## Required

- [Per-path packet protection](/quest/m3/quic-multipath/packet-keys.md) - the dispatch and `multipath()` probe this turns true
