# `@moq/hang/catalog` `Opus`

```ts
export namespace Opus {
	export const DEFAULT_SAMPLE_RATE: 48000;
	export const SAMPLE_RATES: readonly number[];
	export const WARMUP: 80;
	export function channelCount(description: Uint8Array): number;
	export function packetSamples(packet: Uint8Array): number | undefined;
	export function pickRate(rate: number): number;
	export function preSkip(description: Uint8Array): number;
	export function supportsRate(rate: number): boolean;
	export function toDOps(description: Uint8Array): Uint8Array;
}
```
