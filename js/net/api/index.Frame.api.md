# `@moq/net` `Frame`

```ts
import { Instant } from "@moq/clock";

export namespace Frame {
	export class Consumer {
		get created(): Instant | undefined;
		readonly index: number;
		readAll(): Promise<Uint8Array>;
		readChunk(): Promise<Uint8Array | undefined>;
		readonly size: number;
		readonly timestamp: Time.Timestamp;
	}
	export interface Info {
		size: number;
		timestamp: Time.Timestamp;
	}
	export class Producer {
		abort(): void;
		finish(): Group.Producer;
		get remaining(): number;
		readonly size: number;
		readonly timestamp: Time.Timestamp;
		write(chunk: Uint8Array): void;
	}
}
```
