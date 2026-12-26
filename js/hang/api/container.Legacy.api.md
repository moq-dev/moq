# `@moq/hang/container` `Legacy`

```ts
import { AudioConfig } from "@moq/hang/catalog";
import { Duration } from "@moq/clock";
import { Format as Format_1 } from "@moq/hang/container";
import { Group } from "@moq/net";
import { Track } from "@moq/net";
import { VideoConfig } from "@moq/hang/catalog";

export namespace Legacy {
	export { BufferedRange };
	export { BufferedRanges };
	export interface Finished {}
	export class Format implements Format_1 {
		constructor(config: AudioConfig | VideoConfig | "audio" | "data" | "video");
		decode(frame: Uint8Array): Frame[];
		end(frame: Frame): Duration | undefined;
		finishGroup(group: Group.Producer, end?: Duration): void;
		readonly kind: "audio" | "data" | "video";
	}
	export { Frame };
	export class Producer {
		constructor(track: Track.Producer, format: Legacy.Format);
		close(): void;
		cut(end?: Duration): void;
		discontinuity(endpoint?: Duration): void;
		encode(data: Uint8Array | Legacy.Source, pts: Duration, keyframe: boolean): void;
		finish(): Legacy.Finished;
	}
	export interface Source {
		byteLength: number;
		copyTo(buffer: Uint8Array): void;
	}
	export function encodeFrame(source: Uint8Array | Legacy.Source, timestamp: Duration): Uint8Array;
	export function packetDuration(config: AudioConfig): ((payload: Uint8Array) => Duration | undefined) | undefined;
}
```
