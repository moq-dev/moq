# `@moq/hang` `Stats`

```ts
import { Duration } from "@moq/clock";
import { U53 } from "@moq/hang/catalog";
import { ZodMiniType } from "zod/mini";

export namespace Stats {
	export type Ingest = {
		buffer?: Duration | undefined;
		droppedPackets?: U53 | undefined;
		lostPackets?: U53 | undefined;
		retransmittedPackets?: U53 | undefined;
		rtt?: Duration | undefined;
	};
	export const IngestSchema: ZodMiniType<Stats.Ingest, NonNullable<Stats.SnapshotInput["ingest"]>>;
	export type Rendition = {
		bitrate?: U53 | undefined;
		bytes?: U53 | undefined;
		frames?: U53 | undefined;
		keyframes?: U53 | undefined;
		skipped?: U53 | undefined;
	};
	export type RenditionInput = { [K in keyof Stats.Rendition]?: (K extends "bitrate" ? null : never) | number };
	export const RenditionSchema: ZodMiniType<Stats.Rendition, Stats.RenditionInput>;
	export type Snapshot = {
		[key: string]: unknown;
		ingest?: Stats.Ingest | undefined;
		renditions?: Record<string, Stats.Rendition> | undefined;
		transport?: Stats.Transport | undefined;
	};
	export type SnapshotInput = {
		[key: string]: unknown;
		ingest?: undefined | { [K in keyof Stats.Ingest]?: null | number };
		renditions?: Record<string, unknown> | undefined;
		transport?: undefined | { [K in keyof Stats.Transport]?: (K extends "transport" ? string : number) | null };
	};
	export const SnapshotSchema: ZodMiniType<Stats.Snapshot, Stats.SnapshotInput>;
	export const TRACK: "stats.json";
	export type Transport = {
		age?: Duration | undefined;
		creditStalled?: Duration | undefined;
		creditStalls?: U53 | undefined;
		lostBytes?: U53 | undefined;
		lostPackets?: U53 | undefined;
		rate?: U53 | undefined;
		rtt?: Duration | undefined;
		sentBytes?: U53 | undefined;
		transport?: "quic" | "tcp" | "tls" | "unix" | "websocket" | "webtransport" | undefined;
		uptime?: Duration | undefined;
	};
	export const TransportSchema: ZodMiniType<Stats.Transport, NonNullable<Stats.SnapshotInput["transport"]>>;
	export function toJSON(snapshot: Stats.Snapshot): unknown;
}
```
