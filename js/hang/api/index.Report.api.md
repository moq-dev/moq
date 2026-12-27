# `@moq/hang` `Report`

```ts
import { Broadcast } from "@moq/net";
import { Connection } from "@moq/net";
import { Duration } from "@moq/clock";
import { Instant } from "@moq/clock";
import { Track } from "@moq/net";
import { ZodMiniType } from "zod/mini";

export namespace Report {
	export type Direction = "receive" | "send";
	export const INTERVAL: Duration;
	export class Writer<T, I = T> {
		constructor(broadcast: Broadcast.Producer, name: string, schema: ZodMiniType<T, I>);
		finish(): void;
		readonly track: Track.Producer;
		update(value: I): void;
	}
	export function transport(direction: Report.Direction, started: Instant, probe?: Connection.Probe, sample?: Connection.Sample, transport?: Stats.Transport["transport"]): Stats.SnapshotInput["transport"];
}
```
