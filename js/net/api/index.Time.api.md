# `@moq/net` `Time`

```ts
import { Duration } from "@moq/clock";
import { Instant } from "@moq/clock";
import { Wall } from "@moq/clock";

export namespace Time {
	export const Timescale: ((unitsPerSecond: number) => Time.Timescale) & {
		MICRO: Time.Timescale;
		MILLI: Time.Timescale;
		NANO: Time.Timescale;
		SECOND: Time.Timescale;
	};
	export type Timescale = number & {
		readonly _brand: "timescale";
	};
	export class Timestamp {
		constructor(value: number, scale: Time.Timescale);
		as(scale: Time.Timescale): number;
		asMicros(): number;
		asMillis(): number;
		asNanos(): number;
		asSecs(): number;
		static fromDuration(duration: Duration): Time.Timestamp;
		static fromInstant(instant: Instant): Time.Timestamp;
		static fromMicros(us: number): Time.Timestamp;
		static fromMillis(ms: number): Time.Timestamp;
		static fromNanos(ns: number): Time.Timestamp;
		static fromSecs(secs: number): Time.Timestamp;
		static fromWall(wall: Wall): Time.Timestamp;
		isBefore(other: Time.Timestamp): boolean;
		readonly scale: Time.Timescale | undefined;
		static unscaled(key: bigint | number): Time.Timestamp;
		readonly value: number;
	}
}
```
