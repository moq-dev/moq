# @moq/loc

Encode and decode frames for the [Low Overhead Container (LOC)](https://datatracker.ietf.org/doc/draft-ietf-moq-loc/), a lightweight container format defined by the MoQ working group.

Each LOC frame is a small property block (timestamp, optional per-frame timescale) followed by a raw codec bitstream payload. This package is the wire encoding only, matching the Rust [`moq-loc`](https://docs.rs/moq-loc) crate; `@moq/hang`'s `Container.Loc.Format` plugs it into hang's container dispatch.

## Installation

```bash
npm add @moq/loc
```

## Usage

```typescript
import * as Loc from "@moq/loc";

// Encode a frame at the catalog's default timescale, or set `timescale` to override it per frame.
const bytes = Loc.encode({ timestamp: 33_000, payload });

// Decode it back into its raw timestamp, optional timescale, and payload.
const frame = Loc.decode(bytes);
```

## License

MIT OR Apache-2.0
