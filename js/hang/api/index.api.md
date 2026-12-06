# `@moq/hang`

```ts
import { $ZodTypeInternals } from "zod/v4/core";
import { $loose } from "zod/v4/core";
import { $strip } from "zod/v4/core";
import { RelativeBroadcast } from "@moq/hang/catalog";
import { U53 } from "@moq/hang/catalog";
import { U8 } from "@moq/hang/catalog";
import { ZodMiniArray } from "zod/mini";
import { ZodMiniBoolean } from "zod/mini";
import { ZodMiniCustom } from "zod/mini";
import { ZodMiniDefault } from "zod/mini";
import { ZodMiniDiscriminatedUnion } from "zod/mini";
import { ZodMiniEnum } from "zod/mini";
import { ZodMiniJSONSchema } from "zod/mini";
import { ZodMiniLiteral } from "zod/mini";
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

export namespace Agent {
	export type Catalog = infer<typeof Agent.CatalogSchema>;
	export const CatalogSchema: ZodMiniObject<{
		agent: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniObject<{
			events: ZodMiniString<string>;
			role: ZodMiniEnum<{
				agent: "agent";
				participant: "participant";
			}>;
			timeline: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniString<string>>, ZodMiniTransform<string | undefined, string | null>>>;
			tools: ZodMiniBoolean<boolean>;
			version: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
		}, $strip>>, ZodMiniTransform<{
			events: string;
			role: "agent" | "participant";
			timeline?: string | undefined;
			tools: boolean;
			version: U53;
		} | undefined, {
			events: string;
			role: "agent" | "participant";
			timeline?: string | undefined;
			tools: boolean;
			version: U53;
		} | null>>>;
		audio: ZodMiniOptional<ZodMiniObject<{
			renditions: ZodMiniPipe<ZodMiniCustom<globalThis.Record<string, unknown>, globalThis.Record<string, unknown>>, ZodMiniTransform<globalThis.Record<string, {
				bitrate?: U53 | undefined;
				broadcast?: RelativeBroadcast | undefined;
				codec: string;
				container: {
					kind: "legacy";
				} | {
					init: string;
					kind: "cmaf";
				} | {
					kind: "loc";
				} | {
					kind: "raw";
				} | {
					kind: "cts";
				} | {
					kind: "unknown";
					raw: {
						[x: string]: unknown;
						kind: string;
					};
				};
				delay?: U53 | undefined;
				description?: string | undefined;
				enabled?: boolean | undefined;
				jitter?: U53 | undefined;
				label?: string | undefined;
				lang?: string | undefined;
				layout?: string | undefined;
				numberOfChannels: U53;
				sampleRate: U53;
				track?: string | undefined;
				warmup?: U53 | undefined;
			}>, globalThis.Record<string, unknown>>>;
		}, $strip>>;
		binary: ZodMiniOptional<ZodMiniObject<{
			tracks: ZodMiniPipe<ZodMiniCustom<globalThis.Record<string, unknown>, globalThis.Record<string, unknown>>, ZodMiniTransform<globalThis.Record<string, {
				[x: string]: unknown;
				bitrate?: U53 | undefined;
				broadcast?: RelativeBroadcast | undefined;
				delay?: U53 | undefined;
				jitter?: U53 | undefined;
				mime?: string | undefined;
				mode: string;
				track?: string | undefined;
			}>, globalThis.Record<string, unknown>>>;
		}, $strip>>;
		echo: ZodMiniOptional<ZodMiniObject<{
			path: ZodMiniType<RelativeBroadcast, string, $ZodTypeInternals<RelativeBroadcast, string>>;
		}, $strip>>;
		include: ZodMiniOptional<ZodMiniPipe<ZodMiniCustom<globalThis.Record<string, unknown>, globalThis.Record<string, unknown>>, ZodMiniTransform<globalThis.Record<string, {
			broadcast: RelativeBroadcast;
		}>, globalThis.Record<string, unknown>>>>;
		json: ZodMiniOptional<ZodMiniObject<{
			tracks: ZodMiniPipe<ZodMiniCustom<globalThis.Record<string, unknown>, globalThis.Record<string, unknown>>, ZodMiniTransform<globalThis.Record<string, {
				[x: string]: unknown;
				bitrate?: U53 | undefined;
				broadcast?: RelativeBroadcast | undefined;
				delay?: U53 | undefined;
				jitter?: U53 | undefined;
				mode: string;
				schema?: string | undefined;
				track?: string | undefined;
			}>, globalThis.Record<string, unknown>>>;
		}, $strip>>;
		mpegts: ZodMiniOptional<ZodMiniObject<{
			passthrough: ZodMiniOptional<ZodMiniObject<{
				pcrPid: ZodMiniOptional<ZodMiniNumber<number>>;
				randomAccess: ZodMiniDefault<ZodMiniBoolean<boolean>>;
				track: ZodMiniString<string>;
			}, $loose>>;
		}, $loose>>;
		stats: ZodMiniOptional<ZodMiniObject<{
			track: ZodMiniString<string>;
		}, $strip>>;
		sync: ZodMiniOptional<ZodMiniObject<{
			clock: ZodMiniOptional<ZodMiniObject<{
				timescale: ZodMiniDefault<ZodMiniNumber<number>>;
				wall: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
			}, $strip>>;
			interval: ZodMiniOptional<ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>>;
		}, $strip>>;
		text: ZodMiniOptional<ZodMiniObject<{
			renditions: ZodMiniPipe<ZodMiniCustom<globalThis.Record<string, unknown>, globalThis.Record<string, unknown>>, ZodMiniTransform<globalThis.Record<string, {
				broadcast?: RelativeBroadcast | undefined;
				container: {
					kind: "legacy";
				} | {
					init: string;
					kind: "cmaf";
				} | {
					kind: "loc";
				} | {
					kind: "raw";
				} | {
					kind: "cts";
				} | {
					kind: "unknown";
					raw: {
						[x: string]: unknown;
						kind: string;
					};
				};
				delay?: U53 | undefined;
				format: string;
				jitter?: U53 | undefined;
				label?: string | undefined;
				lang?: string | undefined;
				role: string;
				track?: string | undefined;
			}>, globalThis.Record<string, unknown>>>;
		}, $strip>>;
		version: ZodMiniOptional<ZodMiniNumber<number>>;
		video: ZodMiniOptional<ZodMiniObject<{
			display: ZodMiniOptional<ZodMiniObject<{
				height: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
				width: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
			}, $strip>>;
			flip: ZodMiniOptional<ZodMiniBoolean<boolean>>;
			renditions: ZodMiniPipe<ZodMiniCustom<globalThis.Record<string, unknown>, globalThis.Record<string, unknown>>, ZodMiniTransform<globalThis.Record<string, {
				bitrate?: U53 | undefined;
				broadcast?: RelativeBroadcast | undefined;
				codec: string;
				codedHeight?: U53 | undefined;
				codedWidth?: U53 | undefined;
				color?: {
					contentLight?: {
						maxCll: number;
						maxFall: number;
					} | undefined;
					mastering?: {
						blue: {
							x: number;
							y: number;
						};
						green: {
							x: number;
							y: number;
						};
						maxLuminance: number;
						minLuminance: number;
						red: {
							x: number;
							y: number;
						};
						white: {
							x: number;
							y: number;
						};
					} | undefined;
					matrix?: U8 | undefined;
					primaries?: U8 | undefined;
					range?: "full" | "limited" | undefined;
					transfer?: U8 | undefined;
				} | undefined;
				container: {
					kind: "legacy";
				} | {
					init: string;
					kind: "cmaf";
				} | {
					kind: "loc";
				} | {
					kind: "raw";
				} | {
					kind: "cts";
				} | {
					kind: "unknown";
					raw: {
						[x: string]: unknown;
						kind: string;
					};
				};
				delay?: U53 | undefined;
				description?: string | undefined;
				displayAspectHeight?: U53 | undefined;
				displayAspectWidth?: U53 | undefined;
				enabled?: boolean | undefined;
				framerate?: number | undefined;
				interlaced?: boolean | undefined;
				jitter?: U53 | undefined;
				label?: string | undefined;
				optimizeForLatency?: boolean | undefined;
				preference?: number | undefined;
				projection?: {
					kind: "rectilinear";
				} | {
					fov?: number | undefined;
					kind: "equirectangular";
				} | {
					kind: "unknown";
					raw: {
						[x: string]: unknown;
						kind: string;
					};
				} | undefined;
				reorder?: U8 | undefined;
				stereo?: string | undefined;
				track?: string | undefined;
			}>, globalThis.Record<string, unknown>>>;
			rotation: ZodMiniOptional<ZodMiniNumber<number>>;
		}, $strip>>;
	}, $loose>;
	export type Config = infer<typeof Agent.ConfigSchema>;
	export const ConfigSchema: ZodMiniObject<{
		events: ZodMiniString<string>;
		role: ZodMiniEnum<{
			agent: "agent";
			participant: "participant";
		}>;
		timeline: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniString<string>>, ZodMiniTransform<string | undefined, string | null>>>;
		tools: ZodMiniBoolean<boolean>;
		version: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
	}, $strip>;
	export type Record = infer<typeof Agent.RecordSchema>;
	export const RecordSchema: ZodMiniObject<{
		epoch: ZodMiniString<string>;
		event: ZodMiniDiscriminatedUnion<[ZodMiniObject<{
			kind: ZodMiniLiteral<"checkpoint">;
			pending: ZodMiniArray<ZodMiniObject<{
				request: ZodMiniDiscriminatedUnion<[ZodMiniObject<{
					kind: ZodMiniLiteral<"prompt">;
					text: ZodMiniString<string>;
					to: ZodMiniObject<{
						epoch: ZodMiniString<string>;
						path: ZodMiniString<string>;
					}, $strip>;
				}, $strip>, ZodMiniObject<{
					arguments: ZodMiniJSONSchema;
					call: ZodMiniString<string>;
					kind: ZodMiniLiteral<"toolCall">;
					name: ZodMiniString<string>;
					to: ZodMiniObject<{
						epoch: ZodMiniString<string>;
						path: ZodMiniString<string>;
					}, $strip>;
					turn: ZodMiniString<string>;
				}, $strip>, ZodMiniObject<{
					call: ZodMiniString<string>;
					kind: ZodMiniLiteral<"toolResult">;
					ok: ZodMiniBoolean<boolean>;
					to: ZodMiniObject<{
						epoch: ZodMiniString<string>;
						path: ZodMiniString<string>;
					}, $strip>;
					value: ZodMiniJSONSchema;
				}, $strip>], "kind">;
				seq: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
			}, $strip>>;
			receipts: ZodMiniArray<ZodMiniObject<{
				peer: ZodMiniObject<{
					epoch: ZodMiniString<string>;
					path: ZodMiniString<string>;
				}, $strip>;
				through: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
			}, $strip>>;
			turn: ZodMiniOptional<ZodMiniPipe<ZodMiniNullable<ZodMiniObject<{
				id: ZodMiniString<string>;
				phase: ZodMiniEnum<{
					listening: "listening";
					speaking: "speaking";
					thinking: "thinking";
				}>;
			}, $strip>>, ZodMiniTransform<{
				id: string;
				phase: "listening" | "speaking" | "thinking";
			} | undefined, {
				id: string;
				phase: "listening" | "speaking" | "thinking";
			} | null>>>;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"request">;
			request: ZodMiniDiscriminatedUnion<[ZodMiniObject<{
				kind: ZodMiniLiteral<"prompt">;
				text: ZodMiniString<string>;
				to: ZodMiniObject<{
					epoch: ZodMiniString<string>;
					path: ZodMiniString<string>;
				}, $strip>;
			}, $strip>, ZodMiniObject<{
				arguments: ZodMiniJSONSchema;
				call: ZodMiniString<string>;
				kind: ZodMiniLiteral<"toolCall">;
				name: ZodMiniString<string>;
				to: ZodMiniObject<{
					epoch: ZodMiniString<string>;
					path: ZodMiniString<string>;
				}, $strip>;
				turn: ZodMiniString<string>;
			}, $strip>, ZodMiniObject<{
				call: ZodMiniString<string>;
				kind: ZodMiniLiteral<"toolResult">;
				ok: ZodMiniBoolean<boolean>;
				to: ZodMiniObject<{
					epoch: ZodMiniString<string>;
					path: ZodMiniString<string>;
				}, $strip>;
				value: ZodMiniJSONSchema;
			}, $strip>], "kind">;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"ack">;
			receipt: ZodMiniObject<{
				peer: ZodMiniObject<{
					epoch: ZodMiniString<string>;
					path: ZodMiniString<string>;
				}, $strip>;
				through: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
			}, $strip>;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"textDelta">;
			text: ZodMiniString<string>;
			turn: ZodMiniString<string>;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"textFinal">;
			text: ZodMiniString<string>;
			turn: ZodMiniString<string>;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"turn">;
			turn: ZodMiniObject<{
				id: ZodMiniString<string>;
				phase: ZodMiniEnum<{
					listening: "listening";
					speaking: "speaking";
					thinking: "thinking";
				}>;
			}, $strip>;
		}, $strip>, ZodMiniObject<{
			agent: ZodMiniObject<{
				epoch: ZodMiniString<string>;
				path: ZodMiniString<string>;
			}, $strip>;
			kind: ZodMiniLiteral<"interrupt">;
			turn: ZodMiniString<string>;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"sessionEnd">;
		}, $strip>], "kind">;
		seq: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
	}, $strip>;
	export const SUFFIX: ".agent.hang";
	export type Timeline = infer<typeof Agent.TimelineSchema>;
	export const TimelineSchema: ZodMiniObject<{
		at: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
		event: ZodMiniDiscriminatedUnion<[ZodMiniObject<{
			kind: ZodMiniLiteral<"frameArrival">;
		}, $strip>, ZodMiniObject<{
			active: ZodMiniBoolean<boolean>;
			kind: ZodMiniLiteral<"vad">;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"turn">;
			phase: ZodMiniEnum<{
				listening: "listening";
				speaking: "speaking";
				thinking: "thinking";
			}>;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"llmRequest">;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"llmFirstText">;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"llmEnd">;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"ttsRequest">;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"ttsFirstAudio">;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"ttsEnd">;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"audio">;
			span: ZodMiniObject<{
				end: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
				start: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
			}, $strip>;
			track: ZodMiniString<string>;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"word">;
			span: ZodMiniObject<{
				end: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
				start: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
			}, $strip>;
			text: ZodMiniString<string>;
		}, $strip>, ZodMiniObject<{
			kind: ZodMiniLiteral<"retire">;
			track: ZodMiniString<string>;
		}, $strip>], "kind">;
		turn: ZodMiniString<string>;
		version: ZodMiniType<U53, number, $ZodTypeInternals<U53, number>>;
	}, $strip>;
	export const VERSION: 1;
}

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
