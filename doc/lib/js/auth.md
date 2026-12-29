---
title: "@moq/auth"
description: Answer relay auth requests and mint/verify JWTs in TypeScript
---

# @moq/auth

[![npm](https://img.shields.io/npm/v/@moq/auth)](https://www.npmjs.com/package/@moq/auth)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/auth)

TypeScript twin of [`moq-auth`](/lib/rs/moq-auth):

- **Auth server contract**: validate incoming [moq-relay](/bin/relay/auth) requests with `RequestSchema` and build valid grant responses with `GrantSchema.parse(grant)` (covering `publish`/`subscribe`, `dial`/`accept`, `push`/`listen`, `mounts`, `publisher`, `metadata`, `link`, and bitrate caps) in a Worker or Node/Bun server. All exported schemas (`RequestSchema`, `GrantSchema`, `RefusalSchema`, `ClaimsSchema`, `JwkSchema`) are opaque `zod/mini` validators; call `.parse()`/`.safeParse()` rather than classic Zod combinators.
- **JWTs & keys**: generate keys (`SigningKey.generate`), import directional `SigningKey` / `VerifyingKey` / `VerifyingSet`, sign and verify relay tokens (interchangeable with Rust and `moq auth`), and authorize paths against prefix grants (`Prefix`, `Prefixes`, optional `{ path, rate }` bitrate caps).

```bash
bun add @moq/auth
```

Always mint tokens on a backend server (never in the browser) and use asymmetric keys so relays only hold public keys. Example: [`sign-and-verify.ts`](https://github.com/moq-dev/moq/blob/main/js/auth/examples/sign-and-verify.ts).
