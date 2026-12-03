import { Identity } from "@moq/net";
import * as z from "zod/mini";
import { RelativeBroadcastSchema } from "./path.ts";

const number = z.number();
const micros = z.int().check(z.nonnegative());
const fraction = number.check(z.gte(0), z.lte(1));
const dimension = z.int().check(z.positive(), z.lte(0xffff_ffff));
const program = {
	broadcast: RelativeBroadcastSchema,
	instance: z.optional(
		z.pipe(
			z.string(),
			z.transform((text, ctx) => {
				try {
					return Identity.parse(text);
				} catch {
					ctx.issues.push({ code: "custom", message: "invalid named stream identity", input: text });
					return z.NEVER;
				}
			}),
		),
	),
};
const sound = z.object({
	gain: number.check(z.nonnegative()),
	muted: z.optional(z.boolean()),
	pan: z.optional(number.check(z.gte(-1), z.lte(1))),
	delay: z.optional(micros),
});
const child = z.object({
	...program,
	offset: z.optional(z.int()),
	priority: z.optional(z.int().check(z.gte(-128), z.lte(127))),
	toggle: z.optional(z.boolean()),
	sound: z.optional(sound),
});
// A source ID can be any JSON key, including "__proto__", which z.record drops.
const sources = z.pipe(
	z.custom<Record<string, unknown>>((value) => typeof value === "object" && value !== null && !Array.isArray(value)),
	z.transform((raw, ctx) => {
		const entries: [string, z.infer<typeof child>][] = [];
		for (const [id, value] of Object.entries(raw)) {
			const result = child.safeParse(value);
			if (!result.success) {
				ctx.issues.push({ code: "custom", path: [id], message: result.error.message, input: value });
				return z.NEVER;
			}
			entries.push([id, result.data]);
		}
		return Object.fromEntries(entries);
	}),
);
const crop = z
	.object({
		left: z.optional(fraction),
		right: z.optional(fraction),
		top: z.optional(fraction),
		bottom: z.optional(fraction),
	})
	.check(z.refine((c) => (c.left ?? 0) + (c.right ?? 0) < 1 && (c.top ?? 0) + (c.bottom ?? 0) < 1, "empty crop"));
const appearance = {
	crop: z.optional(crop),
	filters: z.optional(z.array(z.object({ kind: z.literal("opacity"), amount: fraction }))),
};
const keyframe = z.object({
	at: micros,
	ease: z.optional(z.enum(["linear", "in", "out", "in_out"])),
	x: z.optional(number),
	y: z.optional(number),
	width: z.optional(number),
	height: z.optional(number),
	...appearance,
});
const picture = z.object({
	source: z.string(),
	rect: z.object({ x: number, y: number, width: number.check(z.positive()), height: number.check(z.positive()) }),
	visible: z.optional(z.boolean()),
	...appearance,
	keyframes: z.optional(
		z
			.array(keyframe)
			.check(
				z.refine((frames) => frames.every((f, i) => !i || f.at >= frames[i - 1].at), "keyframes out of order"),
			),
	),
});

/** The timed composition over a program, with each picture naming an independently timed source. */
export const CompositionSchema = z
	.object({
		version: z.literal(2),
		canvas: z.object({ width: dimension, height: dimension }),
		start: micros,
		program: z.object(program),
		sources: z.optional(sources),
		pictures: z.optional(z.array(picture)),
	})
	.check(
		z.refine(
			(c) => c.pictures?.every((p) => Object.hasOwn(c.sources ?? {}, p.source)) ?? true,
			"picture names a missing source",
		),
	);

/** A version 2 composition. */
export type Composition = z.infer<typeof CompositionSchema>;
