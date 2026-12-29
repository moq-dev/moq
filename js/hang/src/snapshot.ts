import { Duration, Wall } from "@moq/clock";
import * as z from "zod/mini";
import { MOQ_EPOCH_UNIX_MILLIS } from "./catalog/clock.ts";
import { u53Schema } from "./catalog/integers.ts";

/**
 * `value` as JSON carries it, as Rust serializes it: each `Duration` in whole milliseconds, each
 * `Wall` in whole milliseconds since the MoQ epoch, and each absent member of a plain object omitted.
 */
export function toWire(value: unknown): unknown {
	if (Duration.is(value)) return Math.floor(value.asMillis());
	if (Wall.is(value)) return Math.floor(value.asUnixMillis()) - MOQ_EPOCH_UNIX_MILLIS;
	if (Array.isArray(value)) return value.map(toWire);
	// Only plain objects are rebuilt; any other instance, such as a `Date`, keeps its own `toJSON`.
	if (
		typeof value === "object" &&
		value !== null &&
		[Object.prototype, null].includes(Object.getPrototypeOf(value))
	) {
		// fromEntries defines each key as its own property, so `__proto__` stays a key.
		return Object.fromEntries(
			Object.entries(value)
				.filter(([, member]) => member !== undefined)
				.map(([key, member]) => [key, toWire(member)]),
		);
	}
	return value;
}

/**
 * A duration written as whole milliseconds, read as a `Duration`.
 *
 * @internal
 */
export const millisSchema = z.pipe(
	u53Schema,
	z.transform((millis) => Duration.millis(millis)),
);

// An optional measurement, with JSON null decoded as unavailable like Rust Option.
function measurement<T extends z.ZodMiniType>(schema: T) {
	return z.optional(
		z.pipe(
			z.nullable(schema),
			z.transform((value): z.output<T> | undefined => value ?? undefined),
		),
	);
}

/**
 * An optional count or rate, with JSON null decoded as unavailable like Rust Option.
 *
 * @internal
 */
export const measurementSchema = measurement(u53Schema);

/**
 * An optional duration in milliseconds, with JSON null decoded as unavailable like Rust Option.
 *
 * @internal
 */
export const durationMeasurementSchema = measurement(millisSchema);

/**
 * A map keyed by IDs naming `kind` entries (a report's catalog rendition IDs, or a composition's
 * source IDs): any string, `__proto__` included, with every entry parsed by `schema`. Unlike a
 * catalog map, an entry carries no `version`, so none is skipped. Mirrors a Rust
 * `BTreeMap<String, T>`.
 *
 * @internal
 */
export function idMapSchema<T extends z.ZodMiniType, I = unknown>(kind: string, schema: T) {
	return z.pipe(
		// Not `z.record`, which would drop an ID like `__proto__` that JSON.parse keeps as its own.
		// `I` types what a writer passes, independent of what parses out.
		z.custom<Record<string, I>>((value) => typeof value === "object" && value !== null && !Array.isArray(value)),
		z.transform((raw, ctx) => {
			const kept: [string, z.infer<T>][] = [];
			for (const [id, value] of Object.entries(raw)) {
				const result = schema.safeParse(value);
				if (result.success) kept.push([id, result.data]);
				else
					ctx.issues.push({
						code: "custom",
						message: `malformed ${kind} ${id}: ${result.error.message}`,
						input: value,
					});
			}
			// fromEntries defines each key as its own property, so `__proto__` stays an ID.
			return Object.fromEntries(kept) as Record<string, z.infer<T>>;
		}),
	);
}
