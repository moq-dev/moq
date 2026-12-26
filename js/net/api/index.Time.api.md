# `@moq/net` `Time`

```ts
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
		static fromMicros(us: number): Time.Timestamp;
		static fromMillis(ms: number): Time.Timestamp;
		static fromNanos(ns: number): Time.Timestamp;
		static fromSecs(secs: number): Time.Timestamp;
		isBefore(other: Time.Timestamp): boolean;
		static now(): Time.Timestamp;
		readonly scale: Time.Timescale | undefined;
		static unscaled(key: bigint | number): Time.Timestamp;
		readonly value: number;
	}
}
```
