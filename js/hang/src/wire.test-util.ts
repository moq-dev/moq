import { Duration, Wall } from "@moq/clock";
import { MOQ_EPOCH_UNIX_MILLIS } from "./catalog/clock.ts";

/**
 * `value` as a report writes it: each `Duration` in whole milliseconds and each `Wall` in
 * milliseconds since the MoQ epoch, as Rust serializes them, so a parsed report compares to its
 * JSON. @internal
 */
export function wire(value: unknown): unknown {
	if (value instanceof Duration) return Math.floor(value.asMillis());
	if (value instanceof Wall) return value.asUnixMillis() - MOQ_EPOCH_UNIX_MILLIS;
	if (Array.isArray(value)) return value.map(wire);
	if (typeof value === "object" && value !== null) {
		// fromEntries keeps an own `__proto__` key as a key.
		return Object.fromEntries(
			Object.entries(value)
				.filter(([, v]) => v !== undefined)
				.map(([k, v]) => [k, wire(v)]),
		);
	}
	return value;
}
