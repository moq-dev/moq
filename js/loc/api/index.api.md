# `@moq/loc`

```ts
import { Time } from "@moq/net";

export interface Frame {
	payload: Uint8Array;
	timescale?: Time.Timescale;
	timestamp: number;
}

export function decode(buf: Uint8Array): Frame;

export function encode(frame: Frame): Uint8Array;
```
