# `@moq/hang` `Echo`

```ts
import { Duration } from "@moq/clock";
import { Path } from "@moq/net";
import { U53 } from "@moq/hang/catalog";
import { Wall } from "@moq/clock";
import { ZodMiniType } from "zod/mini";

export namespace Echo {
	export type Arrival = {
		timestamp: Duration;
		wall: Wall;
	};
	export const ArrivalSchema: ZodMiniType<Echo.Arrival, { [K in keyof Echo.Arrival]: number }>;
	export type Rendition = {
		arrival?: Echo.Arrival | undefined;
		bytes?: U53 | undefined;
		decoded?: U53 | undefined;
		errors?: U53 | undefined;
		frames?: U53 | undefined;
		late?: U53 | undefined;
		stalled?: Duration | undefined;
		stalls?: U53 | undefined;
		underruns?: U53 | undefined;
	};
	export type RenditionInput = { [K in keyof Echo.Rendition]?: K extends "arrival" ? null | { [T in keyof Echo.Arrival]: number } : number };
	export const RenditionSchema: ZodMiniType<Echo.Rendition, Echo.RenditionInput>;
	export const SUFFIX: ".echo";
	export type Snapshot = {
		[key: string]: unknown;
		renditions?: Record<string, Echo.Rendition> | undefined;
		transport?: Stats.Transport | undefined;
	};
	export type SnapshotInput = {
		[key: string]: unknown;
		renditions?: Record<string, unknown> | undefined;
		transport?: Stats.SnapshotInput["transport"] | undefined;
	};
	export const SnapshotSchema: ZodMiniType<Echo.Snapshot, Echo.SnapshotInput>;
	export const TRACK: "feedback.json";
	export function isEcho(path: Path.Valid): boolean;
	export function toJSON(snapshot: Echo.Snapshot): unknown;
}
```
