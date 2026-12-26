# `@moq/net` `Datagram`

```ts
import { GetPromise } from "@moq/signals";
import { Getter } from "@moq/signals";

export namespace Datagram {
	export class Consumer {
		clone(): Datagram.Consumer;
		close(error?: Error): void;
		info(): Promise<Datagram.Info>;
		readonly name: string;
		get priority(): number;
		recv(): Promise<Datagram.Datagram | undefined>;
		setPriority(value: number): void;
	}
	export interface Datagram {
		payload: Uint8Array;
		timestamp: Time.Timestamp;
	}
	export interface Info {
		priority: number;
		timescale: Time.Timescale | null;
	}
	export class Producer {
		constructor(name: string, properties: Partial<Datagram.Info>);
		close(): void;
		get closed(): GetPromise<Error | null>;
		consume(): Datagram.Consumer;
		finish(): void;
		info(): Promise<Datagram.Info>;
		readonly name: string;
		get priority(): Getter<number | undefined>;
		write(datagram: Datagram.Datagram): void;
	}
}
```
