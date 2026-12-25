import type { Duration } from "@moq/clock";
import type { Track } from "@moq/net";

/**
 * A live join taking each group still within `max` of the live edge. Mirrors the Rust moq-mux
 * `test_util::within`. @internal
 */
export function within(max: Duration | null): Track.Subscription {
	return { ranges: [{ start: { live: { min: null, max } } }] };
}
