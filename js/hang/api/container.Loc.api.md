# `@moq/hang/container` `Loc`

```ts
import { AudioConfig } from "@moq/hang/catalog";
import { Duration } from "@moq/clock";
import { Format as Format_1 } from "@moq/hang/container";
import { Time } from "@moq/net";
import { VideoConfig } from "@moq/hang/catalog";

export namespace Loc {
	export class Format implements Format_1 {
		constructor(kind?: "audio" | "data" | "video");
		constructor(config: AudioConfig | VideoConfig);
		decode(frame: Uint8Array): import("@moq/hang/container").Frame[];
		end(frame: import("@moq/hang/container").Frame): Duration | undefined;
		readonly kind: "audio" | "data" | "video";
	}
	export interface Frame {
		payload: Uint8Array;
		timescale?: Time.Timescale;
		timestamp: number;
	}
	export function decode(buf: Uint8Array): Loc.Frame;
	export function encode(frame: Loc.Frame): Uint8Array;
}
```
