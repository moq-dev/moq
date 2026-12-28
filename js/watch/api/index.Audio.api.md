# `@moq/watch` `Audio`

```ts
import { AudioConfig } from "@moq/hang/catalog";
import { BufferedRanges } from "@moq/hang/container";
import { Duration } from "@moq/clock";
import { Getter } from "@moq/signals";
import { Inputs } from "@moq/signals";
import { Readonlys } from "@moq/signals";
import { Wall } from "@moq/clock";

export namespace Audio {
	export class Decoder {
		constructor(props: Audio.DecoderProps);
		close(): void;
		readonly in: Readonlys<Audio.DecoderInput>;
		readonly out: Readonlys<Audio.DecoderOutput>;
		reset(): void;
		readonly source: Audio.Source;
		readonly sync: Sync;
	}
	export type DecoderInput = {
		enabled: Getter<boolean>;
		priority: Getter<number>;
	};
	export type DecoderOutput = {
		blocked: Getter<boolean>;
		buffered: Getter<BufferedRanges>;
		context: Getter<AudioContext | undefined>;
		ended: Getter<boolean>;
		error: Getter<Error | undefined>;
		jitter: Getter<Duration | undefined>;
		root: Getter<AudioNode | undefined>;
		sampleRate: Getter<number | undefined>;
		stalled: Getter<boolean>;
		stats: Getter<Audio.Stats | undefined>;
		timestamp: Getter<Duration | undefined>;
	};
	export type DecoderProps = Inputs<Audio.DecoderInput> & {
		source: Audio.Source;
		sync: Sync;
	};
	export class Emitter {
		constructor(props: Audio.EmitterProps);
		close(): void;
		readonly decoder: Audio.Decoder;
		readonly in: Readonlys<Audio.EmitterInput>;
		readonly out: Readonlys<Audio.EmitterOutput>;
	}
	export type EmitterInput = {
		muted: Getter<boolean>;
		pan: Getter<number | undefined>;
		paused: Getter<boolean>;
		volume: Getter<number>;
	};
	export type EmitterOutput = {
		enabled: Getter<boolean>;
	};
	export type EmitterProps = Inputs<Audio.EmitterInput> & {
		decoder: Audio.Decoder;
	};
	export class Source {
		constructor(props?: Audio.SourceProps);
		close(): void;
		readonly in: Readonlys<Audio.SourceInput>;
		readonly out: Readonlys<Audio.SourceOutput>;
	}
	export type SourceInput = {
		broadcast: Getter<BroadcastReader | undefined>;
		target: Getter<Audio.Target | undefined>;
	};
	export type SourceOutput = {
		available: Getter<Record<string, AudioConfig>>;
		catalog: Getter<import("@moq/hang/catalog").Audio | undefined>;
		config: Getter<AudioConfig | undefined>;
		error: Getter<Error | undefined>;
		track: Getter<string | undefined>;
	};
	export type SourceProps = Inputs<Audio.SourceInput>;
	export interface Stats {
		accelerated: Duration;
		arrival?: {
			timestamp: Duration;
			wall: Wall;
		};
		bytes: number;
		errors: number;
		frames: number;
		late: number;
		skips: number;
		stalled: Duration;
		stalls: number;
		trimmed: Duration;
		underruns: number;
	}
	export type Target = {
		lang?: string;
		name?: string;
	};
}
```
