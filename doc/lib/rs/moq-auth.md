---
title: moq-auth
description: Relay authorization contract, JWT signing/verification, and embeddable auth server in Rust
---

# moq-auth

[![crates.io](https://img.shields.io/crates/v/moq-auth)](https://crates.io/crates/moq-auth)
[![docs.rs](https://docs.rs/moq-auth/badge.svg)](https://docs.rs/moq-auth)

Rust library for [moq-relay authentication](/bin/relay/auth):

- **Contract types**: `Request`, `Grant` (path prefixes, `root` rewrite, read-only `mounts`, optional [bitrate caps](/bin/relay/auth#bitrate-caps), expiry, revalidation, stats `tier`/`label`/`publisher`, [`metadata`](/bin/relay/auth#connection-metadata), cluster `Link`, [tunnel rights](/bin/relay/auth#tunnel-rights), and [push rights](/bin/relay/auth#push-rights)), and `Refusal`.
- **Keys & JWTs**: inspect and serialize JWKs, import directional `SigningKey` and `VerifyingKey` values, verify with `VerifyingSet`, and path-authorize `Claims` (interchangeable with [`@moq/auth`](/lib/js/auth) and `moq auth`).
- **Leases, gateway guards, and client/server**: `lease::Producer`/`Consumer` for live grant updates and revocation, `guard::{Admitter, Guard}` for standalone gateway admission and lease holding, `Client` (`client` feature, enabled by default; pass `--no-default-features` for JWT/contract types alone), and `serve::Server` (`serve` feature) to embed the reference [auth server](/bin/relay/auth#auth-server) into an Axum router.

```bash
cargo add moq-auth
```

Examples: [`basic.rs`](https://github.com/moq-dev/moq/blob/main/rs/moq-auth/examples/basic.rs), [`asymmetric.rs`](https://github.com/moq-dev/moq/blob/main/rs/moq-auth/examples/asymmetric.rs). API: [docs.rs/moq-auth](https://docs.rs/moq-auth).
