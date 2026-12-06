# `@moq/hang`

```ts
import { $ZodTypeInternals } from "zod/v4/core";
import { $loose } from "zod/v4/core";
import { $strip } from "zod/v4/core";
import { U53 } from "@moq/hang/catalog";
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
		timestamp: ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>;
		wall: ZodMiniPipe<ZodMiniNumber<number>, ZodMiniTransform<Net.Clock.Wall, number>>;
	}, $strip>;
	export type Rendition = infer<typeof Echo.RenditionSchema>;
	export const RenditionSchema: ZodMiniObject<{
		arrival: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniObject<{
			timestamp: ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>;
			wall: ZodMiniPipe<ZodMiniNumber<number>, ZodMiniTransform<Net.Clock.Wall, number>>;
		}, $strip>>, ZodMiniTransform<{
			timestamp: Net.Clock.Duration;
			wall: Net.Clock.Wall;
		} | undefined, {
			timestamp: Net.Clock.Duration;
			wall: Net.Clock.Wall;
		} | null>>>;
		bytes: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		decoded: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		errors: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		frames: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		late: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		stalled: ZodMiniOptional<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>>;
		stalls: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		underruns: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
	}, $strip>;
	export const SUFFIX: ".echo";
	export type Snapshot = infer<typeof Echo.SnapshotSchema>;
	export type SnapshotInput = input<typeof Echo.SnapshotSchema>;
	export const SnapshotSchema: ZodMiniObject<{
		renditions: ZodMiniOptional<ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
			arrival?: {
				timestamp: Net.Clock.Duration;
				wall: Net.Clock.Wall;
			} | undefined;
			bytes?: U53 | undefined;
			decoded?: U53 | undefined;
			errors?: U53 | undefined;
			frames?: U53 | undefined;
			late?: U53 | undefined;
			stalled?: Net.Clock.Duration | undefined;
			stalls?: U53 | undefined;
			underruns?: U53 | undefined;
		}>, Record<string, unknown>>>>;
		transport: ZodMiniOptional<ZodMiniObject<{
			age: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>>, ZodMiniTransform<Net.Clock.Duration | undefined, Net.Clock.Duration | null>>>;
			lostBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			lostPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			rate: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			rtt: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>>, ZodMiniTransform<Net.Clock.Duration | undefined, Net.Clock.Duration | null>>>;
			sentBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			uptime: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>>, ZodMiniTransform<Net.Clock.Duration | undefined, Net.Clock.Duration | null>>>;
		}, $strip>>;
	}, $loose>;
	export const TRACK: "feedback.json";
	export function isEcho(path: Net.Path.Valid): boolean;
	export function toJSON(snapshot: Echo.Snapshot): unknown;
}

export namespace Health {
	export interface Connection {
		evidence: Health.Evidence[];
		lostBytes?: number;
		lostPackets?: number;
		stale?: true;
		verdict: Health.Verdict;
	}
	export interface Evidence {
		input: Health.Input;
		value?: number;
		verdict: Health.Verdict;
	}
	export interface Health {
		interval?: Net.Clock.Duration;
		observer: Health.Observer;
		renditions: Record<string, Health.Rendition>;
		reset?: Health.Reset;
		role: Health.Role;
		stale?: true;
		transport: Health.Connection;
		verdict: Health.Verdict;
	}
	export type Input = "rtt" | "loss" | "headroom" | "skipped" | "late" | "errors" | "stalled";
	export interface Limits<T = number> {
		degraded: T;
		unhealthy: T;
	}
	export interface Observer {
		identity?: Net.Identity.Valid;
		path: Net.Path.Valid;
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
		age: Net.Clock.Duration;
		current: Health.Report<S>;
		interval: Net.Clock.Duration;
		previous?: Health.Report<S>;
	}
	export interface Thresholds {
		publisher: Health.PublisherThresholds;
		stale: Net.Clock.Duration;
		transport: Health.TransportThresholds;
		viewer: Health.ViewerThresholds;
	}
	export interface TransportThresholds {
		headroom: Health.Limits;
		loss: Health.Limits;
		rtt: Health.Limits<Net.Clock.Duration>;
	}
	export type Verdict = "unknown" | "healthy" | "degraded" | "unhealthy";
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
	export type Direction = "send" | "receive";
	export const INTERVAL: Net.Clock.Duration;
	export class Writer<T, I = T> {
		constructor(broadcast: Net.Broadcast.Producer, name: string, schema: ZodMiniType<T, I>);
		finish(): void;
		readonly track: Net.Track.Producer;
		update(value: I): void;
	}
	export function transport(direction: Report.Direction, started: Net.Clock.Instant, probe?: Net.Connection.Probe, sample?: Net.Connection.Sample): Stats.SnapshotInput["transport"];
}

export * as Signals from "@moq/signals";

export namespace Stats {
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
		renditions: ZodMiniOptional<ZodMiniPipe<ZodMiniCustom<Record<string, unknown>, Record<string, unknown>>, ZodMiniTransform<Record<string, {
			bitrate?: U53 | undefined;
			bytes?: U53 | undefined;
			frames?: U53 | undefined;
			keyframes?: U53 | undefined;
			skipped?: U53 | undefined;
		}>, Record<string, unknown>>>>;
		transport: ZodMiniOptional<ZodMiniObject<{
			age: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>>, ZodMiniTransform<Net.Clock.Duration | undefined, Net.Clock.Duration | null>>>;
			lostBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			lostPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			rate: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			rtt: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>>, ZodMiniTransform<Net.Clock.Duration | undefined, Net.Clock.Duration | null>>>;
			sentBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			uptime: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>>, ZodMiniTransform<Net.Clock.Duration | undefined, Net.Clock.Duration | null>>>;
		}, $strip>>;
	}, $loose>;
	export const TRACK: "stats.json";
	export type Transport = infer<typeof Stats.TransportSchema>;
	export const TransportSchema: ZodMiniObject<{
		age: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>>, ZodMiniTransform<Net.Clock.Duration | undefined, Net.Clock.Duration | null>>>;
		lostBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		lostPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		rate: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		rtt: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>>, ZodMiniTransform<Net.Clock.Duration | undefined, Net.Clock.Duration | null>>>;
		sentBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		uptime: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Net.Clock.Duration, U53>>>, ZodMiniTransform<Net.Clock.Duration | undefined, Net.Clock.Duration | null>>>;
	}, $strip>;
	export function toJSON(snapshot: Stats.Snapshot): unknown;
}
```
