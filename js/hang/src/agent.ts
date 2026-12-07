/** Hang extension for MoQ conversations and latency measurements. @module */
import * as z from "zod/mini";
import { u53Schema } from "./catalog/integers.ts";
import { RootSchema } from "./catalog/root.ts";

/** The suffix recommended for agent output broadcast paths. */
export const SUFFIX = ".agent.hang";
/** The catalog extension and record format version. */
export const VERSION = 1;

const role = z.enum(["agent", "participant"]);
const phase = z.enum(["listening", "thinking", "speaking"]);
const turn = z.object({ id: z.string(), phase });
const peer = z.object({ path: z.string(), epoch: z.string() });
const receipt = z.object({ peer, through: u53Schema });
// Tool JSON whose integers stay within ±(2^53-1): JSON.parse rounds a wider one, which then reads unsafe.
function isJson(value: unknown, depth = 0): value is z.core.util.JSONType {
	if (value === null || typeof value === "boolean" || typeof value === "string") return true;
	if (typeof value === "number")
		return Number.isInteger(value) ? Number.isSafeInteger(value) : Number.isFinite(value);
	// Bound recursion over a value built in memory; parsed input is already bounded by its parser.
	if (typeof value !== "object" || depth >= 128) return false;
	const proto = Object.getPrototypeOf(value);
	if (!Array.isArray(value) && proto !== Object.prototype && proto !== null) return false;
	return Object.values(value).every((child) => isJson(child, depth + 1));
}

// Keep arbitrary JSON members, including an own "__proto__" key.
const json = z.custom<z.core.util.JSONType>(isJson);

const request = z.discriminatedUnion("kind", [
	z.object({ kind: z.literal("prompt"), to: peer, text: z.string() }),
	z.object({
		kind: z.literal("toolCall"),
		to: peer,
		turn: z.string(),
		call: z.string(),
		name: z.string(),
		arguments: json,
	}),
	z.object({
		kind: z.literal("toolResult"),
		to: peer,
		call: z.string(),
		ok: z.boolean(),
		value: json,
	}),
]);

/** The root `agent` section of an extended Hang catalog. */
export const ConfigSchema = z.object({
	version: u53Schema,
	role,
	events: z.string(),
	timeline: z.optional(
		z.pipe(
			z.nullable(z.string()),
			z.transform((value) => value ?? undefined),
		),
	),
	tools: z.boolean(),
});
/** Track names and role for an agent or participant broadcast. */
export type Config = z.infer<typeof ConfigSchema>;

/** Hang catalog with the optional agent extension. */
export const CatalogSchema = z.extend(RootSchema, {
	agent: z.optional(
		z.pipe(
			z.nullable(z.looseObject({ version: u53Schema })),
			z.transform((value, ctx) => {
				if (value?.version !== VERSION) return undefined;
				const config = ConfigSchema.safeParse(value);
				if (config.success) return config.data;
				ctx.issues.push({ code: "custom", message: config.error.message, input: value });
				return undefined;
			}),
		),
	),
});
/** Hang catalog with the typed agent extension. */
export type Catalog = z.infer<typeof CatalogSchema>;

const event = z.discriminatedUnion("kind", [
	z.object({
		kind: z.literal("checkpoint"),
		turn: z.optional(
			z.pipe(
				z.nullable(turn),
				z.transform((value) => value ?? undefined),
			),
		),
		pending: z.array(z.object({ seq: u53Schema, request })),
		receipts: z.array(receipt),
	}),
	z.object({ kind: z.literal("request"), request }),
	z.object({ kind: z.literal("ack"), receipt }),
	z.object({ kind: z.literal("textDelta"), turn: z.string(), text: z.string() }),
	z.object({ kind: z.literal("textFinal"), turn: z.string(), text: z.string() }),
	z.object({ kind: z.literal("turn"), turn }),
	z.object({ kind: z.literal("interrupt"), agent: peer, turn: z.string() }),
	z.object({ kind: z.literal("sessionEnd") }),
]);

/** One record in the conversation events window. */
export const RecordSchema = z.object({ epoch: z.string(), seq: u53Schema, event });
/** One record in the conversation events window. */
export type Record = z.infer<typeof RecordSchema>;

const span = z.object({ start: u53Schema, end: u53Schema });
const milestone = z.discriminatedUnion("kind", [
	z.object({ kind: z.literal("frameArrival") }),
	z.object({ kind: z.literal("vad"), active: z.boolean() }),
	z.object({ kind: z.literal("turn"), phase }),
	z.object({ kind: z.literal("llmRequest") }),
	z.object({ kind: z.literal("llmFirstText") }),
	z.object({ kind: z.literal("llmEnd") }),
	z.object({ kind: z.literal("ttsRequest") }),
	z.object({ kind: z.literal("ttsFirstAudio") }),
	z.object({ kind: z.literal("ttsEnd") }),
	z.object({ kind: z.literal("audio"), track: z.string(), span }),
	z.object({ kind: z.literal("word"), text: z.string(), span }),
	z.object({ kind: z.literal("retire"), track: z.string() }),
]);

/** A measurement in a publisher's latency timeline window. */
export const MeasurementSchema = z.object({
	version: z.literal(VERSION),
	turn: z.string(),
	at: u53Schema,
	event: milestone,
});
/** A measurement in a publisher's latency timeline window. */
export type Measurement = z.infer<typeof MeasurementSchema>;
