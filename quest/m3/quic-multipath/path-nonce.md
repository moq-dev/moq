# [M] moq-crypto's packet keys seal per path

## Goal

moq-crypto's default provider seals and opens QUIC packets with RFC 10069
section 2.4's per-path nonce: path 0's nonce is RFC 9001's, so every
connection sends the same bytes as today, and any other path ID mixes into
the nonce. `moq_crypto::provider::per_path` applies the same wrapper to a
rind-based provider an application installs itself.

## Plan

Split out of [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)
(see [the epic](/quest/m3/quic-multipath/README.md)), whose Impact section
already settles `per_path` as public API. Lift from its head `540565525`:
`rs/moq-crypto/src/multipath.rs` (the per-suite cache, the three TLS 1.3
suites with RFC 9001 section 6.6's confidentiality and integrity limits,
`Algorithm`, `PacketKey`, and the tests `rfc10069_nonce`,
`seals_per_path`, and `builds_each_suite_once`), `provider()` installing
`per_path(rind_rustls::default_provider())`, and `per_path` in
`provider.rs`.

This changes the packet keys of every QUIC connection on the default
provider, kuic or not, so it is not a refactor:

- Show path 0 is byte-identical to rind-rustls's own keys across all three
  suites, and run `just test interop --all`.
- Count `endpoint_tls/*` against the merge-base: at most 1% over. Confirm
  the rows run the wrapped keys (a profile of the head shows
  `moq_crypto::multipath::PacketKey`), so the gate measures this change.
- Decide what `per_path` does with a provider that isn't rind-based. Today
  it swaps that provider's packet keys for rind's while keeping its header
  protection; refusing such a provider loudly is the likely answer.

The outside review should look hardest at the nonce construction, the
limits, the fixed 16-byte tag, and the process-wide cache (its lock and
what it is keyed on).

## Hosts

- linux - acceptance counts instructions under Valgrind and reads hardware counters through `perf_event_open`

## Required

- [Real-TLS bench rows](/quest/m3/quic-multipath/tls-bench.md) - the rows this is measured on

## Related

- moq-dev/rind: implementing the per-path nonce in rind-rustls lets moq-crypto drop this module, as PR 9897's follow-ups list
