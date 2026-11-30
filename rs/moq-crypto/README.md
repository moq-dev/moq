[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-crypto

Cryptography the [Media over QUIC](https://moq.dev) crates share: the `provider` module is the
[rind](https://github.com/kixel-ai/rind) rustls provider, and `cpu` re-exports rind's DIT guard.

## Features

Both are off by default. `cpu` adds only rind. `provider` enables it and adds the rustls
integration, so transport crates can use it without a dependency cycle.

## Provider

MoQ's native transports run on rustls' process-default `CryptoProvider`, and on rind when none
is installed. rind requires only the CPU features its target enables at compile time, so it runs
on every CPU the target does:

- `provider::provider()` returns the process default, or rind's provider when none is installed.
  Install another (ring, aws-lc-rs, ...) before building any config to run the transports on it.
- `provider::rind()` returns rind's provider whatever the process installed.
- `provider::install_default()` installs rind as rustls' process default for libraries such as
  reqwest that read it, leaving a provider the process already installed in place.
- `provider::Sha256` takes SHA-256, HMAC-SHA256, and HKDF-SHA256 from a provider's TLS 1.3
  suites, for the transports' keys, fingerprints, and proofs.

`moq_tokio::crypto` re-exports this module's API.
