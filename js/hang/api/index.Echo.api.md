# `@moq/hang` `Echo`

```ts
import { $ZodTypeInternals } from "zod/v4/core";
import { $loose } from "zod/v4/core";
import { $strip } from "zod/v4/core";
import { Duration } from "@moq/clock";
import { Path } from "@moq/net";
import { U53 } from "@moq/hang/catalog";
import { Wall } from "@moq/clock";
import { ZodMiniCatch } from "zod/mini";
import { ZodMiniCustom } from "zod/mini";
import { ZodMiniEnum } from "zod/mini";
import { ZodMiniNullable } from "zod/mini";
import { ZodMiniNumber } from "zod/mini";
import { ZodMiniObject } from "zod/mini";
import { ZodMiniOptional } from "zod/mini";
import { ZodMiniPipe } from "zod/mini";
import { ZodMiniString } from "zod/mini";
import { ZodMiniTransform } from "zod/mini";
import { ZodMiniType } from "zod/mini";
import { infer } from "zod/mini";
import { input } from "zod/mini";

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
	export const TRACK: "feedback.json";
	export function isEcho(path: Path.Valid): boolean;
	export function toJSON(snapshot: Echo.Snapshot): unknown;
}
```
