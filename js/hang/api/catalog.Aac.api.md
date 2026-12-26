# `@moq/hang/catalog` `Aac`

```ts
export namespace Aac {
	export interface Config {
		coreSampleRate: number;
		frameSamples?: 1024 | 960;
		numberOfChannels: number;
		sampleRate: number;
	}
	export const SAMPLE_RATES: readonly number[];
	export function audioSpecificConfig(sampleRate: number, channelCount: number): Uint8Array;
	export function objectType(codec: string): 2 | 29 | 5 | undefined;
	export function parseConfig(asc: Uint8Array): Aac.Config | undefined;
	export function pickRate(rate: number): number;
	export function supportsRate(rate: number): boolean;
}
```
