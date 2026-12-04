# [S] kuic's packet protection takes a path ID

## Goal

kuic's crate-private `PacketKey` seals and opens with a path ID, dispatching
path 0 to rustls's single-path `encrypt_in_place` and `decrypt_in_place` and
other paths to the standard `quic::PacketKey::encrypt_in_place_for_path` and
`decrypt_in_place_for_path`, and its rustls configs report whether every
TLS 1.3 suite can seal per path. Every connection still passes path 0, so
nothing on the wire changes.

## Plan

Split out of [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)
(see [the epic](/quest/m3/quic-multipath/README.md)).

✅ The per-path nonce comes from rustls's standard trait, not from a
moq-crypto wrapper (decided 2026-12-03,
[maintainer](https://github.com/moq-dev/moq/pull/10465#issuecomment-7379505687);
rejected: PR 9897's `moq_crypto::multipath::PacketKey` and public
`per_path`). rustls 0.23.33 added both per-path methods to
`quic::PacketKey` with a default that refuses, and rustls's ring provider
implements them. rind-rustls gains
them in [kixel-ai/rind#1278](https://github.com/kixel-ai/rind/pull/1278);
until that release, the default provider reports no multipath, which is
harmless while every connection uses path 0.

Lift from PR 9897's head `540565525`, calling the standard methods where it
called moq-crypto's wrapper:

- `crypto.rs`: `PacketKey::{encrypt, decrypt}` taking a `path::Id`, and
  `multipath()` on the client and server config traits.
- `crypto/rustls.rs`: the `OnceLock<bool>` probe on `QuicClientConfig` and
  `QuicServerConfig`, so building a handshake never pays for it (PR 9897
  measured 12% on the handshake before that), and the path-0 dispatch. The
  probe asks whether every TLS 1.3 suite's packet key seals on a non-zero
  path, since rind-rustls's `fips` build seals per path only on path 0 and
  kuic's seal unwraps.
- `fuzz/plaintext.rs`, `PartialEncode::finish` taking the path, and call
  sites passing path 0.
- `Cargo.toml`: kuic's `rustls` requirement raised from 0.23.5 to 0.23.33,
  the first release with the per-path methods.

`PartialDecode::duplicate` stays with the protocol.

Add unit tests against rustls's ring provider, a dev-dependency (`ring` is
already in `Cargo.lock`) handed to the test configs, never installed as
the process default: `multipath()` is true for it and false for test
providers whose packet keys keep rustls's default per-path methods or seal
per path only on path 0, so the false cases outlive the rind-rustls bump
and pin the probe to a non-zero path; a key seals and opens on path 3, matches
ring's own `encrypt_in_place_for_path` output, and refuses a packet sealed
for another path; path 0 seals the same bytes as today. Count
`endpoint_tls/*` and the counted rows against the merge-base: at most 1%
over.

## Hosts

- linux - acceptance counts instructions under Valgrind and reads hardware counters through `perf_event_open`

## Related

- [Per-path keys on the default provider](/quest/m3/quic-multipath/path-nonce.md) - turns this probe true for moq's default provider
