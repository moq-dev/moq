# [S] Forward-port the MSF catalog size limit

## Goal

`main` refuses an MSF catalog past the size `release` already refuses, so the
`0.22.0` cut ships no parser that accepts a peer-sized catalog the published
0.5.x line rejects. Rust and JS enforce the same limit.

## Plan

Decided 2026-12-01 (maintainer, /quest-run, from the landed-so-far
[migration audit](/quest/m3/release/migrate-audit.md)): ✅ forward-port a
catalog size limit to `main` as an m2 quest before the cut (rejected: an m3
quest after the cut). A catalog is peer-controlled input, so it needs a bound
by design.

[moq-dev/moq#9288](https://github.com/moq-dev/moq/pull/9288) landed on
`release` only (98aa7a5763). It refuses a serialized catalog over 32 MiB in
`Catalog::from_str` before parsing JSON, and caps the resolved
initialization data at 32 MiB across every serde entry point, counting inline
data once. `main` never got it: it shares resolved `initData` as `Arc<str>`
([moq-dev/moq#7949](https://github.com/moq-dev/moq/pull/7949)), which removes
the reference amplification but leaves no bound on the catalog itself.

- Check the 32 MiB serialized limit where the raw JSON is in hand, before
  parsing: `rs/moq-msf`'s `Catalog::from_str`, which moq-mux's MSF consumer
  (`rs/moq-mux/src/catalog/msf/consumer.rs`) calls for every catalog off the
  network, and any other entry point that holds the bytes. Keep it a private
  constant like #9288's (no public constant, which #9288 also rejected).
  `Catalog`'s `Deserialize` impl can't see serialized bytes (a caller may use
  `serde_json::from_reader`), so it can't enforce this limit.
- Give generic serde callers a separate budget on the decoded data, which
  `Deserialize` can count: #9288's 32 MiB cap on resolved `initData`, counting
  inline data once, or an equivalent bound on what the impl materializes. Drop
  it only if `Arc` sharing provably keeps decoded data within the input's own
  size, and record why.
- Mirror the serialized limit in `@moq/msf`'s `decode(raw: Uint8Array)`, which
  can check `raw.byteLength` before parsing, per AGENTS.md's Rust and JS sync
  rule.
- Port #9288's boundary tests, including its 65-entry compatibility case, and
  add one just over the limit in each language.
- No Rust migration note: published moq-msf 0.5.2 already has #9288. The PR's
  Impact carries a JS note, because published `@moq/msf` 0.3.1 has no byte
  limit, so a catalog over 32 MiB that decodes there fails after the upgrade.
  The note tells publishers to bring existing catalogs within 32 MiB before
  upgrading readers. The cut takes it into `@moq/msf`'s section, as the
  [ledger](/migrate-0.22/formats.md) says.
