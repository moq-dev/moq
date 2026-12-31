[![Documentation](https://docs.rs/moq-crypto/badge.svg)](https://docs.rs/moq-crypto)
[![Crates.io](https://img.shields.io/crates/v/moq-crypto.svg)](https://crates.io/crates/moq-crypto)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-crypto

Cryptography the [Media over QUIC](https://moq.dev) crates share: the `provider` module is the
[rind](https://github.com/kixel-ai/rind) rustls provider, `cpu` re-exports rind's DIT guard, and
`tls` builds the rustls client and server configs the native transports use.

## Features

All are off by default. `cpu` adds only rind. `provider` enables it and adds the rustls
integration, so transport crates can use it without a dependency cycle. `tls` adds the TLS
configs with no QUIC stack or async runtime, and `watch` reloads their files when they change.

## Provider

Set `tls::Listen::provider` or `tls::Connect::provider` in Rust to choose a `CryptoProvider`
per listener or dialer. By default both use rustls' process default, installing rind if needed.
A listener that verifies client certificates needs a TLS 1.3 SHA-256 suite for peer fingerprints.

- `provider::provider()` returns the process default, first installing rind's when none is.
  Install another (ring, aws-lc-rs, ...) before building any config to run the transports on it:
  once MoQ has read the default, rustls refuses another install.
- `provider::rind()` returns a rind provider whatever the process installed, for crypto that stays
  on rind.
- `provider::install_default()` installs rind as rustls' process default for libraries such as
  reqwest that read it, leaving a provider the process already installed in place.
- `provider::Sha256` takes SHA-256, HMAC-SHA256, and HKDF-SHA256 from a provider's TLS 1.3
  suites, for the transports' keys, fingerprints, and proofs.

`moq_tokio::crypto` re-exports this module's API.

## TLS

`tls::Connect` builds a rustls `ClientConfig`, so an HTTPS-only client such as `reqwest` can
present the same identity as a MoQ dial without compiling QUIC. Its `trust` is one `Trust` (platform
or custom roots, pinned fingerprints, or `Insecure`). `leaf_pins` can narrow any trust policy to
one or more SHA-256 leaf certificates while retaining chain and hostname checks. Its `identity` one `ClientIdentity` (key
files that reload when they change, or in-memory DER). `tls::Listen` and `tls::Serve` build the
matching server side, whose `client_auth` is one `ClientAuth`: no client certificates, ones chaining
to its `Roots`, or `Any`.

`tls::cli::Connect` and `tls::cli::Listen` are the same policies as flat command line flags and TOML
keys. `TryFrom` turns each into its typed form, refusing flags that contradict each other.

`moq_tokio::tls` re-exports its config types (not `Watcher` or `FingerprintVerifier`).

For explicit rotation, create a `tls::ReloadTrigger::default()`, assign
`Some(trigger.clone())` to the `Listen::reload` or `Connect::reload` field, or pass `&trigger`
to `Watcher::manual`. These register no OS watches, even with `watch` enabled. After replacing files, call `trigger.reload()` on a
thread that can block. It returns after every live callback has run. Invalid replacements
are logged and the last good material stays in use. Keep the returned watcher or TLS
config alive for as long as it should receive reloads.
