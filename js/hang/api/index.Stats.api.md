# `@moq/hang` `Stats`

```ts
import { $ZodTypeInternals } from "zod/v4/core";
import { $loose } from "zod/v4/core";
import { $strip } from "zod/v4/core";
import { Duration } from "@moq/clock";
import { U53 } from "@moq/hang/catalog";
import { ZodMiniCatch } from "zod/mini";
import { ZodMiniCustom } from "zod/mini";
import { ZodMiniEnum } from "zod/mini";
import { ZodMiniNullable } from "zod/mini";
import { ZodMiniObject } from "zod/mini";
import { ZodMiniOptional } from "zod/mini";
import { ZodMiniPipe } from "zod/mini";
import { ZodMiniString } from "zod/mini";
import { ZodMiniTransform } from "zod/mini";
import { ZodMiniType } from "zod/mini";
import { infer } from "zod/mini";
import { input } from "zod/mini";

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
			creditStalled: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
			creditStalls: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			lostBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			lostPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			rate: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			rtt: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
			sentBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
			transport: ZodMiniOptional<ZodMiniPipe<ZodMiniOptional<ZodMiniNullable<ZodMiniString<string>>>, ZodMiniCatch<ZodMiniOptional<ZodMiniEnum<{
				quic: "quic";
				tcp: "tcp";
				tls: "tls";
				unix: "unix";
				websocket: "websocket";
				webtransport: "webtransport";
			}>>>>>;
			uptime: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
		}, $strip>>;
	}, $loose>;
	export const TRACK: "stats.json";
	export type Transport = infer<typeof Stats.TransportSchema>;
	export const TransportSchema: ZodMiniObject<{
		age: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
		creditStalled: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
		creditStalls: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		lostBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		lostPackets: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		rate: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		rtt: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
		sentBytes: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>, ZodMiniTransform<U53 | undefined, U53 | null>>>;
		transport: ZodMiniOptional<ZodMiniPipe<ZodMiniOptional<ZodMiniNullable<ZodMiniString<string>>>, ZodMiniCatch<ZodMiniOptional<ZodMiniEnum<{
			quic: "quic";
			tcp: "tcp";
			tls: "tls";
			unix: "unix";
			websocket: "websocket";
			webtransport: "webtransport";
		}>>>>>;
		uptime: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniPipe<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>, ZodMiniTransform<Duration, U53>>>, ZodMiniTransform<Duration | undefined, Duration | null>>>;
	}, $strip>;
	export function toJSON(snapshot: Stats.Snapshot): unknown;
}
```
