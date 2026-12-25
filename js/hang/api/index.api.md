# `@moq/hang`

```ts
import { $ZodTypeInternals } from "zod/v4/core";
import { $loose } from "zod/v4/core";
import { $strip } from "zod/v4/core";
import { Broadcast } from "@moq/net";
import { Connection } from "@moq/net";
import { Duration } from "@moq/clock";
import { Group } from "@moq/net";
import { Identity } from "@moq/net";
import { Instant } from "@moq/clock";
import { Path } from "@moq/net";
import { Track } from "@moq/net";
import { U53 } from "@moq/hang/catalog";
import { Wall } from "@moq/clock";
import { ZodMiniCustom } from "zod/mini";
import { ZodMiniNullable } from "zod/mini";
import { ZodMiniNumber } from "zod/mini";
import { ZodMiniObject } from "zod/mini";
import { ZodMiniOptional } from "zod/mini";
import { ZodMiniPipe } from "zod/mini";
import { ZodMiniTransform } from "zod/mini";
import { ZodMiniType } from "zod/mini";
import { infer } from "zod/mini";
import { input } from "zod/mini";

export * as Catalog from "@moq/hang/catalog";

export * as Container from "@moq/hang/container";

export namespace Echo {
	export type Arrival = infer<typeof Echo.ArrivalSchema>;
	export const ArrivalSchema: ZodMiniObject<{
		timestamp: ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>;
		wall: ZodMiniPipe<ZodMiniNumber<number>, ZodMiniTransform<Wall, number>>;
	}, $strip>;
	export type Rendition = infer<typeof Echo.RenditionSchema>;
	export type RenditionInput = input<typeof Echo.RenditionSchema>;
	export const RenditionSchema: ZodMiniObject<{
		arrival: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniObject<{
			timestamp: ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>;
			wall: ZodMiniPipe<ZodMiniNumber<number>, ZodMiniTransform<Wall, number>>;
		}, $strip>>, ZodMiniTransform<undefined | {
			timestamp: Duration;
			wall: Wall;
		}, null | {
			timestamp: Duration;
			wall: Wall;
		}>>>;
		bytes: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		decoded: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		errors: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		frames: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		late: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		stalled: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>;
		stalls: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		underruns: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	}, $strip>;
	export const SUFFIX: ".echo";
	export type Snapshot = infer<typeof Echo.SnapshotSchema>;
	export type SnapshotInput = input<typeof Echo.SnapshotSchema>;
	export const SnapshotSchema: ZodMiniObject<{
		renditions: ZodMiniOptional<ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
			arrival?: undefined | {
				timestamp: Duration;
				wall: Wall;
			};
			bytes?: U53 | undefined;
			decoded?: U53 | undefined;
			errors?: U53 | undefined;
			frames?: U53 | undefined;
			late?: U53 | undefined;
			stalled?: Duration | undefined;
			stalls?: U53 | undefined;
			underruns?: U53 | undefined;
		}>, Record<string, unknown>>>>;
		transport: ZodMiniOptional<ZodMiniObject<{
			age: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
			lostBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			lostPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			rate: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			rtt: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
			sentBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			uptime: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
		}, $strip>>;
	}, $loose>;
	export const TRACK: "feedback.json";
	export function isEcho(path: Path.Valid): boolean;
	export function toJSON(snapshot: Echo.Snapshot): unknown;
}

export namespace Health {
	export interface Connection {
		bitrate?: number;
		evidence: Health.Evidence[];
		lostBytes?: number;
		lostPackets?: number;
		span?: Duration;
		stale?: true;
		verdict: Health.Verdict;
	}
	export interface Evidence {
		input: Health.Input;
		value?: number;
		verdict: Health.Verdict;
	}
	export interface Health {
		interval?: Duration;
		observer: Health.Observer;
		renditions: Record<string, Health.Rendition>;
		reset?: Health.Reset;
		role: Health.Role;
		stale?: true;
		transport: Health.Connection;
		verdict: Health.Verdict;
	}
	export type Input = "errors" | "headroom" | "late" | "loss" | "rtt" | "skipped" | "stalled";
	export interface Limits<T = number> {
		degraded: T;
		unhealthy: T;
	}
	export interface Observer {
		identity?: Identity.Valid;
		path: Path.Valid;
	}
	export interface PublisherThresholds {
		skipped: Health.Limits;
	}
	export interface Rendition {
		bitrate?: number;
		bytes?: number;
		evidence: Health.Evidence[];
		frames?: number;
		verdict: Health.Verdict;
	}
	export interface Report<S> {
		observer: Health.Observer;
		snapshot: S;
	}
	export type Reset = "decrease" | "replaced";
	export type Role = "publisher" | "viewer";
	export interface Sample<S> {
		age: Duration;
		current: Health.Report<S>;
		interval: Duration;
		previous?: Health.Report<S>;
	}
	export interface Thresholds {
		publisher: Health.PublisherThresholds;
		stale: Duration;
		transport: Health.TransportThresholds;
		viewer: Health.ViewerThresholds;
	}
	export interface TransportThresholds {
		headroom: Health.Limits;
		loss: Health.Limits;
		rtt: Health.Limits<Duration>;
	}
	export type Verdict = "degraded" | "healthy" | "unhealthy" | "unknown";
	export interface ViewerThresholds {
		errors: Health.Limits;
		late: Health.Limits;
		stalled: Health.Limits;
	}
	export function defaultThresholds(): Health.Thresholds;
	export function publisher(sample: Health.Sample<Stats.Snapshot>, thresholds?: Health.Thresholds): Health.Health;
	export function toJSON(health: Health.Health): unknown;
	export function viewer(sample: Health.Sample<Echo.Snapshot>, thresholds?: Health.Thresholds): Health.Health;
	export function withUptime<S extends {
		transport?: Stats.Transport;
	}>(sample: Health.Sample<S>, previous: Health.Report<S>): Health.Sample<S>;
}

export * as Net from "@moq/net";

export namespace Report {
	export type Direction = "receive" | "send";
	export const INTERVAL: Duration;
	export class Writer<T, I = T> {
		constructor(broadcast: Broadcast.Producer, name: string, schema: ZodMiniType<T, I>);
		finish(): void;
		readonly track: Track.Producer;
		update(value: I): void;
	}
	export function transport(direction: Report.Direction, started: Instant, probe?: Connection.Probe, sample?: Connection.Sample): Stats.SnapshotInput["transport"];
}

export * as Signals from "@moq/signals";

export namespace Stats {
	export type Ingest = infer<typeof Stats.IngestSchema>;
	export const IngestSchema: ZodMiniObject<{
		buffer: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
		droppedPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		lostPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		retransmittedPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		rtt: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
	}, $strip>;
	export type Rendition = infer<typeof Stats.RenditionSchema>;
	export type RenditionInput = input<typeof Stats.RenditionSchema>;
	export const RenditionSchema: ZodMiniObject<{
		bitrate: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		bytes: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		frames: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		keyframes: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		skipped: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	}, $strip>;
	export type Snapshot = infer<typeof Stats.SnapshotSchema>;
	export type SnapshotInput = input<typeof Stats.SnapshotSchema>;
	export const SnapshotSchema: ZodMiniObject<{
		ingest: ZodMiniOptional<ZodMiniObject<{
			buffer: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
			droppedPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			lostPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			retransmittedPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			rtt: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
		}, $strip>>;
		renditions: ZodMiniOptional<ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
			bitrate?: U53 | undefined;
			bytes?: U53 | undefined;
			frames?: U53 | undefined;
			keyframes?: U53 | undefined;
			skipped?: U53 | undefined;
		}>, Record<string, unknown>>>>;
		transport: ZodMiniOptional<ZodMiniObject<{
			age: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
			lostBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			lostPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			rate: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			rtt: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
			sentBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			uptime: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
		}, $strip>>;
	}, $loose>;
	export const TRACK: "stats.json";
	export type Transport = infer<typeof Stats.TransportSchema>;
	export const TransportSchema: ZodMiniObject<{
		age: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
		lostBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		lostPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		rate: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		rtt: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
		sentBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		uptime: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
	}, $strip>;
	export function toJSON(snapshot: Stats.Snapshot): unknown;
}

export namespace Thumbnail {
	export class Consumer {
		constructor(track: Track.Consumer, range?: Track.Range);
		close(): void;
		next(): Promise<Group.Frame | undefined>;
	}
}
```
