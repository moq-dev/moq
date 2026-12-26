# `@moq/hang/container` `Cts`

```ts
import { AudioConfig } from "@moq/hang/catalog";
import { Duration } from "@moq/clock";
import { Format as Format_1 } from "@moq/hang/container";
import { Time } from "@moq/net";
import { VideoConfig } from "@moq/hang/catalog";

export namespace Cts {
	export class Format implements Format_1 {
		constructor(config: AudioConfig | VideoConfig | "audio" | "data" | "video");
		decode(frame: Uint8Array, timestamp: Time.Timestamp): Frame[];
		end(frame: Frame): Duration | undefined;
		readonly kind: "audio" | "data" | "video";
	}
}
```
