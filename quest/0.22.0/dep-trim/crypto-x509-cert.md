# [M] Replace x509-parser in moq-crypto with x509-cert 0.3

## Goal

`moq-crypto` (`tls` feature) replaces private `x509-parser 0.18.1` with RustCrypto's
`x509-cert 0.3` (built exclusively on `const-oid 0.10`, `der 0.8`, and `spki 0.8`,
all already locked in `Cargo.lock` with zero new transitive crates), removing 14 net
crates from every TLS-enabled binary (`asn1-rs`, `asn1-rs-derive`, `asn1-rs-impl`,
`der-parser`, `oid-registry`, `rusticata-macros`, duplicate `synstructure 0.13`,
duplicate `nom 7.1.3`, `num-bigint`, `num-integer`, `data-encoding`, `lazy_static`,
`minimal-lexical`, `displaydoc`) while preserving `PeerIdentity` and `Certificate`
behavior.

Non-goals: changing `moq-crypto`'s public API or certificate verification semantics.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit): ✅ adopt
`x509-cert 0.3` (`default-features = false, features = ["std"]`) on the workspace's
existing `der 0.8` + `spki 0.8` + `const-oid 0.10` stack (rejected: keeping
`x509-parser 0.18`; hand-writing a custom ~120-line DER/SAN/DN parser on `der 0.8`).

Implementation:

1. Replace `x509-parser = "0.18"` in root `Cargo.toml:260` and
   `rs/moq-crypto/Cargo.toml:42,65` with
   `x509-cert = { version = "0.3", default-features = false, features = ["std"] }`
   (verify zero extra transitive crates in `Cargo.lock`: `x509-cert 0.3.2` requires
   only `const-oid ^0.10`, `der ^0.8`, and `spki ^0.8`).
2. Rewrite the 5 private X.509 readers in `rs/moq-crypto/src/tls/mod.rs:1877-2186`
   onto `x509_cert::Certificate::from_der`:
   - `subject_name`: first `GeneralName::DnsName` in the `SubjectAltName` extension
     (`x509_cert::ext::pkix::SubjectAltName`), falling back to Subject CommonName
     (`const_oid::db::rfc4519::CN`).
   - `serial`: lowercase hex of `tbs_certificate.serial_number.as_bytes()` without
     leading zeros (or `"0"` for all-zero), matching existing behavior.
   - `issuer`: preserve **byte-identical** output to today's `x509-parser`
     `X509Name::to_string()` (RDNs in encoded order separated by `", "`, rather than
     RFC 4514 reversed order without spaces), because `rs/moq-relay/src/auth.rs:1472`
     sends `tls.issuer` in every admission request to external auth servers. Add a
     unit test covering multi-RDN issuers (e.g. `C=US, O=Example, CN=Edge CA`)
     verified against `x509-parser`'s exact current output.
   - `not_after`: `tbs_certificate.validity.not_after.to_unix_duration()` saturated
     into `kio::clock::Wall`.
   - `signed_by`: compare raw DER `issuer` vs `subject` bytes, extract
     `signature_algorithm.oid` bytes and `subject_public_key_info.subject_public_key.raw_bytes()`,
     and slice the **original raw `tbsCertificate` TLV bytes directly from the
     input DER** (do not re-encode the parsed `TbsCertificate` struct, which can
     drop explicitly encoded ASN.1 defaults such as `critical = FALSE` and break
     valid signatures). Add a unit test verifying signature validation on a
     certificate with an explicitly encoded DER default.
3. Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`
   (check whether `.config/hakari.toml`'s `num-bigint` exclude is now removable).
   Verify `x509-parser`, `asn1-rs*`, `der-parser`, `oid-registry`, `rusticata-macros`,
   and `synstructure 0.13.2` are gone from `Cargo.lock`.
4. Run `cargo nextest run -p moq-crypto -p moq-tokio -p moq-relay -p moq-auth` and
   `just ci` (including `just api-diff`).

Public API: none (`x509-parser` is private to `moq-crypto`). Wire: none.

## Related

- [Audit dependencies](/quest/0.24/audit-deps.md) - recurring dependency audit
