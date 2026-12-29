<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

# @moq/hang

[![npm version](https://img.shields.io/npm/v/@moq/hang)](https://www.npmjs.com/package/@moq/hang)
[![TypeScript](https://img.shields.io/badge/TypeScript-ready-blue.svg)](https://www.typescriptlang.org/)

Core media library for [Media over QUIC](https://moq.dev/) (MoQ). Provides shared primitives used by [`@moq/watch`](https://www.npmjs.com/package/@moq/watch) and [`@moq/publish`](https://www.npmjs.com/package/@moq/publish), built on top of [`@moq/net`](https://www.npmjs.com/package/@moq/net).

## Features

- **Catalog** - JSON track describing tracks and codec properties (`video`, `audio`, `text`, `thumbnail`, `json`, `binary`, `sync`, `stats`, `include`, `mpegts`)
- **Container** - Media framing: CMAF (fMP4), Legacy (varint-timestamp + raw codec bitstream), LOC, CTS, and Raw
- **Codec helpers** - `Catalog.Aac`, `Catalog.Opus`, and `Catalog.Hex` for the codec fields a catalog carries, plus latency computation. No WebCodecs polyfill or browser detection: `@moq/watch` and `@moq/publish` load the libav fallback ([`@moq/libav`](https://www.npmjs.com/package/@moq/libav)) themselves

Browser support detection is provided by [`<moq-watch-support>`](https://www.npmjs.com/package/@moq/watch) and [`<moq-publish-support>`](https://www.npmjs.com/package/@moq/publish).

## Installation

```bash
bun add @moq/hang
# or
npm add @moq/hang
```

## JavaScript API

```typescript
import * as Hang from "@moq/hang";

// Catalog - describes tracks and their codec properties
import * as Catalog from "@moq/hang/catalog";

// Container - Legacy, LOC, CTS, and Raw framing
import * as Container from "@moq/hang/container";

// CMAF decoding is a separate synchronous module, loaded only when needed.
import * as Cmaf from "@moq/hang/cmaf";
// Cmaf.decodeInitSegment, Cmaf.decodeDataSegment, Cmaf.Format
// Container.Legacy.Producer writes frames; Container.Consumer reads a Format.
```

For watching and publishing, use the dedicated packages:

```typescript
import * as Watch from "@moq/watch";
import * as Publish from "@moq/publish";
```

## Related Packages

- **[@moq/watch](https://www.npmjs.com/package/@moq/watch)** - Subscribe to and render MoQ broadcasts
- **[@moq/publish](https://www.npmjs.com/package/@moq/publish)** - Publish media to MoQ broadcasts
- **[@moq/net](https://www.npmjs.com/package/@moq/net)** - Core pub/sub transport protocol
- **[@moq/signals](https://www.npmjs.com/package/@moq/signals)** - Reactive signals library

## License

Licensed under either:

- Apache License, Version 2.0 ([LICENSE-APACHE](https://github.com/moq-dev/moq/blob/main/LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT) or http://opensource.org/licenses/MIT)
