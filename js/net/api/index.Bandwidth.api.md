# `@moq/net` `Bandwidth`

```ts
import { Getter } from "@moq/signals";

export namespace Bandwidth {
	export class Allocator implements Bandwidth.Handle {
		constructor(estimate?: Getter<number | undefined>);
		close(): void;
		static lowest(allocators: Iterable<Bandwidth.Handle>): Bandwidth.Handle;
		reserve(track: Track.Demand, max: number): Bandwidth.Reservation;
		static unlimited(): Bandwidth.Allocator;
	}
	export interface Handle {
		reserve(track: Track.Demand, max: number): Bandwidth.Reservation;
	}
	export class Reservation implements Disposable {
		[Symbol.dispose](): void;
		close(): void;
		peek(): number | undefined;
		get rate(): Getter<number | undefined>;
		update(max: number): void;
	}
	export class Viewer implements Disposable {
		[Symbol.dispose](): void;
		close(): void;
		peek(): number | undefined;
		get rate(): Getter<number | undefined>;
		update(max: number): void;
	}
	export class Viewers {
		constructor(estimate?: Getter<number | undefined>);
		static readonly MAX_TARGET: number;
		close(): void;
		setTarget(target: number | undefined): void;
		readonly target: Getter<number>;
		watch(max: number): Bandwidth.Viewer;
	}
}
```
