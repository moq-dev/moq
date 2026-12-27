<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

# @moq/net

[![npm version](https://img.shields.io/npm/v/@moq/net)](https://www.npmjs.com/package/@moq/net)
[![TypeScript](https://img.shields.io/badge/TypeScript-ready-blue.svg)](https://www.typescriptlang.org/)

A TypeScript [Media over QUIC](https://moq.dev/) (MoQ) client for both browsers and server JS/TS environments.
`@moq/net` is the **networking layer**: real-time pub/sub with built-in caching, fan-out, and prioritization, on top of QUIC. At session setup it negotiates one of two wire protocols, either the simplified [moq-lite](https://doc.moq.dev/concept/moq-lite) protocol or the full IETF [moq-transport](https://datatracker.ietf.org/doc/draft-ietf-moq-transport/) draft.

Check out [hang](https://www.npmjs.com/package/@moq/hang) for a higher-level media library that uses this package.

> **Note:** moq-lite is a subset of moq-transport and is forwards compatible with it, so this client works with any moq-transport CDN (ex. [Cloudflare](https://moq.dev/blog/first-cdn/)). See the [compatibility docs](https://doc.moq.dev/concept/moq-lite#what-moq-lite-leaves-out) for details.

## Quick Start

```bash
npm add @moq/net
# or
pnpm add @moq/net
bun add @moq/net
yarn add @moq/net
# etc
```

## Server-side usage

`@moq/net` works on both browsers and servers, however in JS/TS server environments (Node, Bun, and Deno) WebTransport is not yet available, so `@moq/net` will default to WebSockets communication with the relay. Node 22+ is required because the packages use `Promise.withResolvers` and `AbortSignal.any` unconditionally.

You can optionally enable `WebTransport` and full HTTP3/Quic on server environments with the following (experimental) [polyfill](https://github.com/fails-components/webtransport)

```bash
npm install @fails-components/webtransport
npm install @fails-components/webtransport-transport-http3-quiche
```

Which you would load as follows

```javascript
import { WebTransport, quicheLoaded } from '@fails-components/webtransport';
global.WebTransport = WebTransport;
import * as Moq from '@moq/net'
await quicheLoaded; //This is a promise, connect after it resolves
```

## Examples

- **[Connection](https://github.com/moq-dev/moq/blob/main/js/net/examples/connection.ts)** - Connect to a MoQ relay server
- **[Publishing](https://github.com/moq-dev/moq/blob/main/js/net/examples/publish.ts)** - Publish data to a broadcast
- **[Subscribing](https://github.com/moq-dev/moq/blob/main/js/net/examples/subscribe.ts)** - Subscribe to and receive broadcast data
- **[Discovery](https://github.com/moq-dev/moq/blob/main/js/net/examples/discovery.ts)** - Discover broadcasts announced by the server
- **[Waiting](https://github.com/moq-dev/moq/blob/main/js/net/examples/wait.ts)** - Wait for one known broadcast to come online, and follow it
- **[Server side usage](https://github.com/sb2702/webcodecs-examples/tree/main/src/moq-server)** - Publish from browser to a server

## Connection diagnostics

Read a reconnecting connection's recent faults while investigating a drop or handover.
For example, send the current state to a worker when the user reports a problem.

```ts
import type { Connection } from "@moq/net";

export function report(connection: Connection, worker: Worker) {
    worker.postMessage({
        status: connection.status.peek(),
        transport: connection.transport.peek(),
        reconnects: connection.reconnects.peek(),
        events: connection.diagnostics.snapshot(),
    });
}
```

Each snapshot copies up to 64 events, oldest first. `at` is in monotonic milliseconds
on the sending clock. The first dial has `sequence` 1. Every retry or handover starts
another dial and increments `reconnects`, even if it fails. A draining session keeps
its original number. A WebSocket fallback within one dial adds no reconnect.

Handles sharing a loop see its history and count. Switching URLs or versions follows
the new loop. A disabled or closed handle reads an empty history and zero reconnects.
Look for `session_closed` to find the last close. Compare `sessionCode` with
`Moq.SessionCode` and `streamCode` with `Moq.StreamCode` for reporting.
Treat reasons as untrusted peer text. A `credit_stall` marks a stream open that
ran out of credit. For WebSocket send-credit counters, use `await connection.stats()`.

## Integer precision

Group identities and relative group counts use `bigint`. Frame indices, timestamps,
and durations use bounded numbers and refuse unsafe wire values. See
[wire integer precision](https://github.com/moq-dev/moq/blob/main/js/net/INTEGERS.md) for the field-by-field limits.

## License

Licensed under either:

- Apache License, Version 2.0 ([LICENSE-APACHE](https://github.com/moq-dev/moq/blob/main/LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT) or http://opensource.org/licenses/MIT)
